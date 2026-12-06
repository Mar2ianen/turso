# Отдельная проверка Quint finding: fsync failure

## Сопоставление модели с Rust

- В `model/small/small.qnt`, `wal_sync_err` оставляет `wdirty` и `wtcut` неизменными. Набор байтов/кадров, который мог стать durable до ошибки, задаётся недетерминированно (`ks`), а dirty-обязательство остаётся до следующего успешного sync.
- В `core/storage/wal.rs`, `WalFile::sync` очищает atomic `dirty` только внутри callback успешного completion. При `Err` callback оставляет его установленным, пишет debug trace и сбрасывает только флаг `syncing`.
- WAL writes отмечают `dirty=true` при фиксации подготовленных кадров и при завершении append. Поэтому Rust bool — грубая абстракция множества незафиксированных байтов модели: он не позволяет забыть, что WAL требует sync, но не описывает какие байты уже дошли до устройства.
- В `core/storage/pager.rs`, `commit_phase_wait_sync` повторно требует fsync при `full_sync` и `wal.is_dirty()`. При ошибке `sync_commit_wal` сбрасывает `prepared_frames`, не публикует ack и возвращает ошибку, если включён `data_sync_retry`. Следующая транзакция/операция, требующая durability, видит сохранённый dirty-флаг и снова синхронизирует WAL.
- Поэтому переход `wal_sync_err` соответствует консервативному состоянию Rust: неизвестная частичная durable-запись разрешена; успешный ACK не создаётся; последующий sync обязан покрыть прежние записи. Это подтверждает конкретное соответствие перехода, но не всё пространство поведения ОС и устройства.

## Проверки и пределы

- `model/check_bindings.py` повторно проверен на том же model source HEAD. Он строит MIR call graph для функций, отмеченных `@code`, и сверяет хеши связанных функций с `model/bindings.lock`; exit code 0. Это защищает от незамеченного изменения Rust call graph, но не доказывает смысловую эквивалентность каждого Quint transition.
- Повторно выполнено на Quint 0.35.0: typecheck `small.qnt` завершился с exit 0, 10 000 случайных трасс `AckedSurvivesCrash` (seed `0x2f0d8e2bc886e7ca`, max 100 шагов); нарушений не найдено. Это bounded randomized check, не исчерпывающее доказательство.
- Контрпример исходной версии модели и исправление сохранены в `quint-original-counterexample.itf.json` и `quint-model-failure-semantics.patch`.
- Следующий независимый gate для потенциального upstream finding — targeted Rust test с ошибкой WAL fsync, подтверждением отсутствия ACK/видимости, повторным sync после последующей транзакции и crash recovery. PR не создавался.
