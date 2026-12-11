# T11 — Tantivy FTS: report

Status: REVIEW (slices). Independent review: composite
APPROVE-WITH-FIXES, ru APPROVE-WITH-FIXES (docs 40-byte unification
applied and pushed as `c285a1225f` on t11-ru-tokenizer). Goal
completion is NOT claimed yet — see open gaps.

Score-sort investigation (2026-12-11): the historical `8fa381ab`
secondary-order test was ported (`4d7fb6fb7c` on t11-composite-top-k)
and passes both on the composite branch and on the fork-main-equivalent
ru branch without any code fix. The limit-only pattern guard and the
index-method collation skip already exist in the pinned base in
generalized form (`provided_by_index_method`); the December optimizer
rewrite handles retained secondary ORDER BY. No reimplementation was
needed; the ported test pins the behaviour.

Branches (both on pinned fork main `0a340583ea`, pushed to fork):

- `t11-composite-top-k` = `48df0fc951` + `9a9fa9fb72`
  (cherry-picks of `14936cc`, `951e7d3` without `research/T18.*`
  patch artifacts; code+tests only in `core/index_method/fts/`).
- `t11-ru-tokenizer` = 6 cherry-picked commits from PR #13269 head
  `51c91eea` (ends `19c71246d0`): `ru_stem` registration,
  yo-to-ye filter before Russian stemming, tests, docs.
  Cherry-pick of the older minimal `0c5bbdd` was not used.

## Composite Top-K behaviour (verified by tests)

- New pattern 0: `ORDER BY score DESC, rowid ASC LIMIT ?` (others
  renumbered 1..7). Bounded BinaryHeap per segment (worst hit at root,
  NaN-safe `total_cmp`), missing rowid fast field is a query error.
- Segment merge: k-way heap merge over sorted per-segment lists,
  emits only K (no extra O(S*K) flattened vector; Tantivy still
  materializes segment fruits).
- Known limits (from patch reports, confirmed in audit): custom
  collector visits every match (`requires_scoring=true`) — Block-WAND
  pruning lost on this path; no OFFSET pattern; rowid ASC only;
  TEXT `doc_id` tie-break not covered.

## Tests run (raw logs: reports/raw/T11/, T11-ru/)

- Composite branch: `cargo test -p turso_core --features fts composite`
  -> the 2 new tests PASS (`composite_order_pattern_is_registered...`,
  `composite_top_k_is_only_used...` expecting ties `[-7, 7]`).
  Note: without `--features fts` the whole fts test module is cfg'd out.
  All `index_method::fts::tests`: 23 PASS. fmt PASS.
- Ru branch: fts unit 21 PASS, integration
  `test_fts_ru_stem_tokenizer_matches_russian_word_forms` PASS,
  `make -C sqlite/conformance run-one FILE=turso-sqltests/fts.sqltest`
  — All tests passed. fmt PASS.

## Open gaps before T11 VERIFIED

- (Resolved by investigation, see Status) `8fa381ab` behaviour already
  holds on the pinned base; test ported and passing. No code change.
- Benchmark composite vs score-only path (lab t18 harness repointed)
  to quantify Block-WAND loss; historical lab probe: secondary ORDER BY
  15.945ms vs score LIMIT 0.545ms on RuBQ (pre-patch root cause).
- Ru tokenizer: if upstream merges PR #13269, drop the fork branch;
  do not touch upstream PR without owner instruction (it is already
  the owner's PR).
- Segment merge here is Top-K list merging, not on-disk segment merging.

## Integration

Composite branch is 2 commits on pinned base; ru branch 6 commits on
pinned base. Both touch `fts/mod.rs` in different regions — expect a
small textual merge at integration, to be done on the integration branch.
