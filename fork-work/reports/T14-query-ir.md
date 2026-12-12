# T14 — Query IR / optimizer passes: report

Status: REVIEW (slice 1; review APPROVE-WITH-FIXES applied: stored-schema folding symmetry + reopen test, edge-case unit tests, FIXME/comment updates).
Branch: `t14-query-ir` on pinned base `0a340583ea`, pushed to fork.
Worktree `wt/t14-query-ir`.

## Audit conclusions

- No general CSE, predicate pushdown, or AST constant folding exists
  on the pin; join reorder, redundant-sort elimination, aggregate
  rewrites, HAVING->WHERE, OR factoring and emission-time AND/OR
  simplification already exist. IVM's operator DAG over bound plans
  is the standing precedent: passes over bound `ast::Expr`/`Plan`,
  no parallel IR type needed for slice 1.
- Recommended seat: normalization at the end of `bind_names`
  (single choke point before planner copies expressions).

## Slice 1 changes

New `core/translate/expr/const_fold.rs`, called from `bind_names`
(skipped for stored-schema expressions):

- Folds `+ - * & | << >>` and unary `-`/`~` over integer literals
  (incl. hex, parenthesized, unary-negative operands) with checked
  i64 ops; results encoded in parser shape (negative as unary minus).
- Declines (leaves for VDBE): overflow, division/modulo, shifts
  outside 0..64, any non-integer operand — preserving SQLite
  reached-only and PostgreSQL plan-time error semantics.
- Function-call subtrees skipped (binder already cloned their args
  into aggregate/window entries); subquery bodies not descended.
- Fixpoint pre-order walk with identity-fold guard (canonical
  negative literals encode to themselves; caught by hanging unit
  tests during development, fixed and covered).

## Evidence (logs reports/raw/T14/)

- Unit tests 5 PASS (nested fixpoint, overflow/division decline,
  shifts/unary, function-subtree untouched, hex literals).
- New sqltest `turso-sqltests/constant-folding.sqltest` 5/5 PASS
  (results/typeof, overflow declines to REAL, LIMIT 1-1 -> 0 rows,
  NULL/text semantics, division unchanged).
- EXPLAIN shows LIMIT counter folded to Integer 0.
- Regressions: optimizer unit 62 PASS, util 75 PASS, groupby
  default sqltest PASS; clippy/fmt PASS.
- `scripts/diff.sh` smoke PASS; overflow case differs only in float
  formatting (sqlite ...7758e+18 vs turso ...78e+18) — declined
  fold, pre-existing formatting divergence, not a fold result change.

## Open before T14 VERIFIED

- Independent review done (APPROVE-WITH-FIXES); F1/F2/F3 applied.
- Schema-expression equivalence decision: query `3` vs stored
  `(1+2)` index expressions will not match (safe-side perf miss);
  deliberate tested decision needed before folding stored schema.
- Differential fuzzer run (fixed seed) and full sqltest corpora run.
- Further passes by risk order from audit: redundant-sort audit
  tests (TODO at optimizer/order.rs:138), general CSE design
  (register lifetime/invalidation), predicate pushdown — each a
  separate slice. No latency claim: benefit shown is insn-count /
  planner-shortcut level only.
