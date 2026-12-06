# Russian FTS tokenizer — research branch

This branch restores the tokenizer-only hunks found in the archived `T18.1.patch.diff`: Tantivy `SimpleTokenizer` → `LowerCaser` → `Stemmer(Language::Russian)`, registered as `ru_stem` and accepted in FTS options. The mixed original patch remains in the local archive, not on this isolated branch; its composite Top-K and diagnostic profiling hunks were excluded.

This is a research candidate, not an upstream-ready change. The archived T18.1 diff has no isolated tokenizer regression test. The local morphology and RuBQ experiments are retained below as result/harness material; do not treat these as a substitute for semantic tests covering normalization, `ё/е`, mixed-language text, updates, rollback, reopen, or highlighting.

The RuBQ retrieval dataset is CC-BY-SA-4.0 per its pinned dataset card; raw corpus text is not copied into this branch. See `ATTRIBUTION.md` and the result provenance.
