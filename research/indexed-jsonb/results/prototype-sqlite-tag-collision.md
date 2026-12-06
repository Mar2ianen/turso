# Regression evidence: SQLite tag collision in standalone prototype

**Scope:** only `prototype/src/lib.rs`, not Turso's production source.

## Reproducer / baseline failure

The lazy SQLite side-index prototype shares low-nibble tag values with the experimental native layouts. Encode this JSON with the SQLite-compatible prototype:

```json
{"a":[1,2,{"nested":"value"}],"b":"text"}
```

Then corrupt byte 0 from `0xcc` to `0x59` and call `lookup([Key("a")])`. Before the fix, SQLite scalar tag 9 fell through to the experimental `SEQUENTIAL` object arm. The code interpreted bytes 1..5 as a native member count and aborted while attempting a **141,733,920,784-byte** allocation. The multi-mutation reproducer also reached this state at deterministic seed 71.

## Fix

Dispatch now guards native-layout tags with `!sqlite` and SQLite object/array tags with `sqlite`; the tag namespaces no longer cross. The dedicated test `sqlite_scalar_tag_collision_does_not_enter_native_object_index` asserts the malformed scalar is handled as a miss. `mutated_encoded_inputs_do_not_panic_during_path_lookup` applies 250 deterministic two-byte corruptions to each of four encodings (1,000 cases).

## Verification

Baseline raw reproducer output: `prototype-tag-collision-baseline-fail.txt`; process aborted with allocator failure (not catchable as a Rust panic). Patched prototype: both regression tests pass. Full prototype suite: **12 passed, 0 failed**; raw output in `prototype-tests.txt`.

No upstream or production file was changed. Broader malformed-binary fuzzing and allocation-bound validation remain open.
