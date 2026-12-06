# T21 — аудит байтовых длин и относительных offsets

Проверены `relative.rs` (экспериментальный relocatable layout), основные encoder/decoder файлы prototype и тесты после исправления duplicate-key mutation.

## Результат аудита

- Строковые и числовые payload lengths записываются через `as_bytes().len()`, ключевые lengths — через `key.len()`, а все сохранённые lengths и offsets имеют `u32` byte-based representation. UTF-8 проверяется при валидации до создания borrowed views.
- Для контейнерных ссылок encoder сохраняет `child_or_key_at - container_start`; validator восстанавливает абсолютный адрес как `container_start + relative_offset` и требует совпадения с последовательным cursor внутри границы контейнера. Перенос nested subtree оставляет внутренние offsets валидными.
- Добавлены тесты с кириллическими ключом/значением (`4` Unicode scalars против `8` UTF-8 bytes для ключа; `8` против `16` для значения), явной проверкой origin и размера полей. Добавлен тест, что offset за пределами родительского контейнера отклоняется.
- Ранее исправленный duplicate-key тест теперь проверяет равенство реальных байтов ключей после прибавления container origin.

## Верификация

```text
cargo fmt --manifest-path .../prototype/Cargo.toml
cargo test --manifest-path .../prototype/Cargo.toml
24 passed, 0 failed
```

Аудит и тесты относятся только к standalone experimental prototype. Они не доказывают совместимость формата с SQLite/Turso/PostgreSQL и не заменяют fuzzing/property tests на больших и глубоко вложенных бинарных документах. Постоянное хранилище или production код не менялись.
