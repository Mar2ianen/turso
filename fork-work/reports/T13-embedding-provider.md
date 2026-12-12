# T13 — Embedding Provider API: report

Status: REVIEW (slice 1; review APPROVE-WITH-FIXES applied: documented limit/cancel semantics, added top-level-error/count-mismatch/byte-chunking/norm tests, 9 unit tests PASS).
Branch: `t13-embedding` = `d0c725a0` on pinned base `0a340583ea`,
pushed to fork. Worktree `wt/t13-embedding`.

## Audit conclusions

- No embedding/provider/inference code exists on the pin; vectors are
  100% user-supplied today. Natural seam: provider `Vec<f32>` ->
  existing `Vector::from_f32` -> `vector_serialize`.
- Core is a synchronous step machine, so the core trait is sync;
  async shape is provided for bindings layers (AuthTokenFn precedent).
  Statement interrupt maps to the cancel token in future integration.
- No content-addressed cache precedent; JsonCacheCell lessons
  (bounded LRU, never cache failures) applied with exact-text keys
  (hash-only keys rejected by design).

## Slice 1 changes (new `core/embedding/` module)

- `EmbeddingProvider` sync trait + `EmbeddingModelInfo`
  (model/version/dims/vector_type/normalize), `EmbeddingInputKind`
  (Document/Query in cache key), cancel token, limits
  (batch items/bytes, max in-flight backpressure).
- `EmbeddingEngine`: aligned per-item results, within-batch dedup,
  chunking by items/bytes, validation (dim count, finiteness, norm),
  failures never cached, cancellation leaves no cache entries.
- `EmbeddingCache`: bounded LRU (items + approx bytes), exact-text
  content keys including model version and kind.
- Async trait + future alias documented for bindings; no tokio or ML
  dependencies added. No storage/VDBE integration yet.

## Evidence (logs reports/raw/T13/)

- Unit tests 6 PASS: ordering/dedup/cache-hit, Query-vs-Document
  separation, chunking bound, validation failures + retry success,
  pre-cancelled token (zero provider calls), backpressure top-level
  error, model-version miss on shared cache, async wrapper over mock.
- Clippy `-D warnings` PASS; fmt PASS.

## Open before T13 VERIFIED

- Independent review.
- Connection registration (`register_embedding_provider`) mirroring
  static-extension/collation precedents.
- Deferred-generation integration: capture (rowid, content-key) in
  write txn, generate after commit, publish searchable only in a
  later transaction; discard on rollback (index-method lifecycle at
  `core/index_method/mod.rs` stage/commit hooks). Visibility rule
  documented in module doc, not implemented.
- Real EmbeddingGemma provider in bindings + end-to-end
  write-to-searchable timing (lab npz corpora usable only via
  env-gated ignored tests, never committed).
- Persistent/on-disk cache, SQL surface, quantization conversion.
