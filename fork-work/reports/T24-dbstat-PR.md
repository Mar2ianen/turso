# PR draft — core: add dbstat virtual table

Status: **draft prepared 2026-12-15; NOT opened.** Branch
`t24-dbstat-upstream` @ `59bb14c329` on the fork
(`Mar2ianen/turso`), based on `upstream/main` `870f919318`.
Open upstream only after explicit owner approval.

## Title

`core: add dbstat virtual table`

## Body

### Background

Turso has no `dbstat` virtual table, so SQLite tooling that
depends on it (`sqlite3_analyzer`, the CLI `.diskused`
command, page-level space diagnostics from rusqlite users)
cannot run against Turso databases. `sqlite_dbpage` exists,
but there is no way to ask how much space each table/index
actually consumes.

### Problem

Implementing dbstat naively (materialize all rows, parse
pages by first byte, ignore corruption) produces silently
wrong numbers on corrupt or merely unusual files: overflow
pages misclassified by their first byte, bogus child pointers
aborting the scan, aggregate mode missing entirely, and
hidden-column/table-valued invocation forms rejected.

### Solution

Add `core/dbstat.rs`: a streaming walker over the pager
abstraction, wrapped in the SQLite vtab contract.

- Full column contract: name, path, pageno, pagetype, ncell,
  payload, unused, mx_payload, pgoffset, pgsize, plus hidden
  `schema` and `aggregate` columns with SQLite semantics
  (aggregate mode: one row per B-tree, path/pagetype/pgoffset
  NULL, pageno = page count).
- Roots are collected by an in-order scan of the
  `sqlite_schema` B-tree (the same source SQLite uses), so
  row order, duplicate roots (WITHOUT ROWID + PK autoindex)
  and backing indexes match.
- Overflow pages are identified by traversal context, not by
  first byte; partial final overflow pages report their
  remaining payload. Corrupt pages (bad type byte, out-of-
  range references, invalid cells/freeblocks, oversized
  varints) emit `corrupted` rows and the scan continues
  with other B-trees. Depth is capped at 32 and visited
  pages are tracked with a bitmap (hash-set fallback).
- Predicate pushdown on name/schema/aggregate in
  `xBestIndex`, with SQLite argv conversion semantics
  (NULL matches nothing, numeric/blob conversion, aggregate
  rechecked rather than omitted). Outer-dependent terms are
  rejected with ConstraintViolation so joins rescan dbstat
  innermost instead of returning wrong rows.
- Snapshot is the caller's pager read transaction; schema
  and pager are resolved per-database (main/temp/attached)
  at filter time. MVCC databases return an explicit error
  (their live roots are not file B-trees). Empty databases
  return zero rows.
- Gated like `sqlite_dbpage`: `cli_only` feature,
  superuser-only.

### Results

- Differential vs SQLite 3.55 on identical files:
  byte-identical output (all columns, per-page and
  aggregate modes, unordered and ordered, TVF forms).
- Seeded corruption fuzz (140 single-byte mutations):
  identical output after alignment fixes.
- New conformance tests: `dbstat.sqltest` (3 tests) and
  permanent corruption/encryption integration tests.
- Full sqlite-sqltests corpus: 14,444 passed; the 11
  failures in unrelated areas reproduce on upstream/main.
- Cold/warm parity bench on a 1.04M-page file vs SQLite:
  identical outputs; wall time within noise of SQLite,
  identical physical read volumes, LIMIT streams.
- Three independent review rounds (correctness x2,
  performance) with all findings addressed.

### Known limitations (documented in code)

- `CREATE VIRTUAL TABLE ... USING dbstat` unsupported
  (same framework limitation as `sqlite_dbpage`).
- Truncated-file pages report `corrupted` (the pager does
  not zero-pad short reads like SQLite's VFS).
- ORDER BY consumption is implemented by ordering roots,
  but the VDBE sorter decision does not yet elide the
  sorter for internal vtabs.
