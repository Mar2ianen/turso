//! `dbstat` virtual table: per-page physical storage statistics
//! with the full SQLite contract (10 visible columns plus the
//! hidden `schema` and `aggregate` columns, table-valued
//! invocation `dbstat(schema)` / `dbstat(schema, aggregate)`,
//! and aggregate mode: one row per B-tree with path/pagetype/
//! pgoffset NULL and pageno = page count).
//!
//! Architecture (mirrors the Turso "LLVM of databases"
//! strategy): the Walker below is a frontend-independent
//! storage-diagnostics core over the pager abstraction — it
//! knows pages, B-tree types and overflow chains, nothing
//! about SQL. This file is the SQLite-frontend adapter
//! (virtual-table shape, constraint pushdown, column typing).
//! A PostgreSQL adapter (pgstatindex-style) would reuse the
//! same walker core against that frontend's page layout —
//! intentionally not shortcut here.
//!
//! Snapshot contract: rows are produced by reading pages
//! through the caller connection's pager inside its read
//! transaction, so results reflect one consistent snapshot
//! (WAL frames beyond the snapshot are invisible; no writes
//! are performed). Concurrent writers/checkpoints do not
//! affect a running scan beyond normal snapshot visibility;
//! schema changes reload `sqlite_schema` roots from the
//! schema snapshot captured at `filter()` time. Read-only
//! and encrypted databases work through the same pager path.
//! Corrupt pages (bad types, out-of-bounds offsets, cyclic
//! freeblock/overflow chains, duplicate page references) are
//! skipped or truncated safely — never panics or hangs; a
//! page referenced twice (corruption) is reported once via
//! the seen-bitmap.
//!
//! Semantics were differential-tested against SQLite's own
//! dbstat on identical files (all columns, both modes).
//!
//! Gating mirrors `sqlite_dbpage`: the module is compiled
//! only under the `cli_only` feature (the `tursodb` CLI).
//! Rationale: like dbpage it reads raw file pages; keeping
//! it out of library builds avoids exposing physical-layout
//! details to embedders by default. (SQLite ships dbstat
//! behind SQLITE_ENABLE_DBSTAT_VTAB; either way it is an
//! explicit opt-in, unlike core tables.)

use crate::ast;
use crate::storage::pager::Pager;
use crate::sync::Arc;
use crate::sync::RwLock;
use crate::util::IOExt;
use crate::vtab::{column_definition, InternalVirtualTable, InternalVirtualTableCursor};
use crate::{Connection, Result, Value};
use turso_ext::{ConstraintInfo, ConstraintOp, IndexInfo, OrderByInfo, ResultCode};

const DBSTAT_TABLE_NAME: &str = "dbstat";

#[derive(Debug)]
pub(crate) struct DbStatTable;

impl DbStatTable {
    pub fn new() -> Self {
        Self
    }
}

impl InternalVirtualTable for DbStatTable {
    fn name(&self) -> String {
        DBSTAT_TABLE_NAME.to_string()
    }

    fn columns(&self) -> Vec<ast::ColumnDefinition> {
        vec![
            column_definition("name", "TEXT"),
            column_definition("path", "TEXT"),
            column_definition("pageno", "INTEGER"),
            column_definition("pagetype", "TEXT"),
            column_definition("ncell", "INTEGER"),
            column_definition("payload", "INTEGER"),
            column_definition("unused", "INTEGER"),
            column_definition("mx_payload", "INTEGER"),
            column_definition("pgoffset", "INTEGER"),
            column_definition("pgsize", "INTEGER"),
            column_definition("schema", "TEXT HIDDEN"),
            column_definition("aggregate", "BOOLEAN HIDDEN"),
        ]
    }

    fn superuser_only(&self) -> bool {
        // Like sqlite_dbpage/btree_dump: dbstat exposes the
        // physical file layout, which row-level security
        // would otherwise hide.
        true
    }

    fn open(&self, conn: Arc<Connection>) -> Result<Arc<RwLock<dyn InternalVirtualTableCursor>>> {
        Ok(Arc::new(RwLock::new(DbStatCursor::new(conn))))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        // Push down equality constraints on name (col 0), the
        // hidden schema (col 10) and hidden aggregate (col 11).
        // idx_num bits: 1=name, 2=schema, 4=aggregate. argv
        // indices are assigned in that fixed priority order so
        // filter() can decode positionally.
        //
        // Outer-dependent (unusable) Eq terms on these columns
        // must not be consumed from the outer loop position:
        // the mode/filter argv would be read before the outer
        // row exists, silently returning wrong rows. Reject
        // this plan position (ConstraintViolation -> planner
        // discards the access method), forcing dbstat to the
        // inner loop where the term is usable and rescanned
        // per outer row — the same forcing SQLite achieves
        // with SQLITE_CONSTRAINT.
        let has_unusable_eq = constraints.iter().any(|c| {
            !c.usable && c.op == ConstraintOp::Eq && matches!(c.column_index, 0 | 10 | 11)
        });
        if has_unusable_eq {
            return Err(ResultCode::ConstraintViolation);
        }
        let has = |col: usize| {
            constraints
                .iter()
                .any(|c| c.usable && c.column_index == col as u32 && c.op == ConstraintOp::Eq)
        };
        let has_name = has(0);
        let has_schema = has(10);
        let has_agg = has(11);
        let mut idx_num = 0i32;
        if has_name {
            idx_num |= 1;
        }
        if has_schema {
            idx_num |= 2;
        }
        if has_agg {
            idx_num |= 4;
        }
        // Assign argv indices in fixed priority order
        // (name, schema, aggregate) to the FIRST usable Eq
        // constraint per column; later duplicates get no argv
        // (the engine rechecks them — duplicate argv indices
        // are a hard error upstream). Aggregate is consumed
        // for mode selection but NOT omitted: SQLite rechecks
        // it against the emitted 0/1 cell with BOOLEAN
        // affinity, which is what makes aggregate=2/'true'
        // shapes behave as they do; mirror that.
        let first_eq = |col: u32| {
            constraints
                .iter()
                .position(|c| c.usable && c.column_index == col && c.op == ConstraintOp::Eq)
        };
        let mut next_argv = 1u32;
        let mut designated: [Option<(usize, u32)>; 3] = [None, None, None];
        for (slot, col) in [(0usize, 0u32), (1, 10), (2, 11)] {
            if let Some(pos) = first_eq(col) {
                designated[slot] = Some((pos, next_argv));
                next_argv += 1;
            }
        }
        let constraint_usages = constraints
            .iter()
            .enumerate()
            .map(|(i, constraint)| {
                let mut usage = ConstraintUsage {
                    argv_index: None,
                    omit: false,
                };
                if constraint.op == ConstraintOp::Eq && constraint.usable {
                    for (slot, found) in designated.iter().enumerate() {
                        if let Some((pos, argv)) = found {
                            if *pos == i {
                                usage.argv_index = Some(*argv);
                                // aggregate (slot 2) rechecked by engine
                                usage.omit = slot != 2;
                                break;
                            }
                        }
                    }
                }
                usage
            })
            .collect();
        // ORDER BY consumption: only [name ASC] or
        // [name ASC, path ASC] (SQLite dbstat's contract).
        // Encoded as idx_num bit 8; the walker sorts roots by
        // name when set so output is already in order. Note:
        // the VDBE sorter decision does not yet read
        // order_by_consumed for internal vtabs (EXPLAIN still
        // shows USE SORTER), so this is forward-compatible
        // ordering, not yet sorter elision.
        let order_by_consumed = matches!(
            order_by
                .iter()
                .map(|o| (o.column_index, o.desc))
                .collect::<Vec<_>>()
                .as_slice(),
            [(0, false)] | [(0, false), (1, false)]
        );
        if order_by_consumed {
            idx_num |= 8;
        }
        Ok(IndexInfo {
            idx_num,
            idx_str: None,
            order_by_consumed,
            estimated_cost: 1.0,
            estimated_rows: 1_000_000,
            constraint_usages,
        })
    }
}

use turso_ext::ConstraintUsage;

#[derive(Clone, Debug)]
struct DbStatRow {
    name: String,
    /// None in aggregate mode (SQLite contract).
    path: Option<String>,
    pageno: i64,
    /// None in aggregate mode.
    pagetype: Option<&'static str>,
    ncell: i64,
    payload: i64,
    unused: i64,
    mx_payload: i64,
    /// (pageno-1)*page_size; None in aggregate mode.
    pgoffset: Option<i64>,
    pgsize: i64,
}

/// One pending page visit. `path` is the SQLite dbstat path:
/// root btree page "/", descent appends "%03x/" per cell index,
/// overflow appends "%03x+%06x" (cell index, chain index).
struct Frame {
    name: Arc<str>,
    path: String,
    pgno: i64,
    /// For overflow pages: (remaining payload bytes, chain index).
    overflow: Option<(i64, i64)>,
    depth: u32,
}

/// Row for a page that fails validation (bad type byte,
/// out-of-range reference, corrupt cells/freeblocks):
/// SQLite reports pagetype "corrupted" with zeroed counters
/// and keeps scanning other btrees.
/// Append `v` as lowercase hex, zero-padded to at least
/// `width` digits (SQLite %03x/%06x path segments).
fn push_hex(out: &mut String, v: u64, width: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    let mut n = 0usize;
    let mut x = v;
    loop {
        buf[n] = HEX[(x & 0xf) as usize];
        n += 1;
        x >>= 4;
        if x == 0 {
            break;
        }
    }
    for _ in n..width {
        out.push('0');
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

fn corrupted_row(frame: &Frame, page_size: i64) -> DbStatRow {
    corrupted_row_stats(frame, page_size, 0, 0)
}

/// Corrupted row carrying header-derived partial stats
/// (frag + unallocated, accumulated mx_payload) when the
/// page header was parseable — closer to SQLite, which
/// reports partial header stats for corrupt pages. Zeroed
/// for unknown-type/out-of-range pages.
fn corrupted_row_stats(frame: &Frame, page_size: i64, unused: i64, mx_payload: i64) -> DbStatRow {
    DbStatRow {
        name: frame.name.to_string(),
        path: Some(frame.path.clone()),
        pageno: frame.pgno,
        pagetype: Some("corrupted"),
        ncell: 0,
        payload: 0,
        unused,
        mx_payload,
        pgoffset: Some((frame.pgno - 1).max(0) * page_size),
        pgsize: page_size,
    }
}

/// Visited-page tracking: bitmap when the database page
/// count is sane (8 bytes per 512 pages), hash set fallback
/// for corrupt/huge headers. Insert returns true when the
/// page was newly seen (first visit wins; duplicates from
/// corrupt references are skipped).
enum Seen {
    Bitmap(Vec<u64>),
    Set(std::collections::HashSet<i64>),
}

/// Above this page count a bitmap would exceed 32 MiB;
/// fall back to the hash set.
const SEEN_BITMAP_MAX_PAGES: i64 = 1 << 28;

impl Seen {
    fn new(page_count: i64) -> Self {
        if page_count > 0 && page_count <= SEEN_BITMAP_MAX_PAGES {
            Seen::Bitmap(vec![0u64; ((page_count + 64) / 64) as usize])
        } else {
            Seen::Set(std::collections::HashSet::new())
        }
    }

    fn insert(&mut self, pgno: i64) -> bool {
        match self {
            Seen::Bitmap(bits) => {
                if pgno <= 0 {
                    return false;
                }
                let w = (pgno as usize) / 64;
                if w >= bits.len() {
                    return false;
                }
                let mask = 1u64 << (pgno as usize % 64);
                let word = &mut bits[w];
                if *word & mask != 0 {
                    false
                } else {
                    *word |= mask;
                    true
                }
            }
            Seen::Set(set) => set.insert(pgno),
        }
    }
}

/// Per-root accumulator for aggregate mode.
#[derive(Clone)]
struct AggAcc {
    name: Arc<str>,
    pages: i64,
    ncell: i64,
    payload: i64,
    unused: i64,
    mx_payload: i64,
}

impl AggAcc {
    fn add(&mut self, row: &DbStatRow) {
        self.pages += 1;
        self.ncell += row.ncell;
        self.payload += row.payload;
        self.unused += row.unused;
        self.mx_payload = self.mx_payload.max(row.mx_payload);
    }

    fn into_row(self, page_size: i64) -> DbStatRow {
        DbStatRow {
            name: self.name.to_string(),
            path: None,
            pageno: self.pages,
            pagetype: None,
            ncell: self.ncell,
            payload: self.payload,
            unused: self.unused,
            mx_payload: self.mx_payload,
            pgoffset: None,
            pgsize: self.pages * page_size,
        }
    }
}

struct Walker {
    pager: Arc<Pager>,
    usable: i64,
    page_size: i64,
    page_count: i64,
    stack: Vec<Frame>,
    seen: Seen,
    aggregate: bool,
    agg: Option<AggAcc>,
    /// Reused per-page pending-frames buffer (cleared per page).
    pending_scratch: Vec<Frame>,
}

impl Walker {
    fn new(
        pager: Arc<Pager>,
        page_size: i64,
        page_count: i64,
        aggregate: bool,
        name_filter: Option<&str>,
        sort_roots_by_name: bool,
    ) -> Result<Self> {
        let usable = pager.usable_space() as i64;
        let mut roots = scan_schema_roots(&pager, usable, name_filter)?;
        if sort_roots_by_name {
            // ORDER BY name[,path] consumption: roots are
            // contiguous stack runs, so name-sorted roots +
            // in-btree path order = global (name,path) order.
            roots.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let mut stack: Vec<Frame> = roots
            .into_iter()
            .map(|(name, root)| Frame {
                name: Arc::from(name.as_str()),
                path: "/".to_string(),
                pgno: root,
                overflow: None,
                depth: 0,
            })
            .collect();
        stack.reverse();
        Ok(Self {
            pager,
            usable,
            page_size,
            page_count,
            stack,
            seen: Seen::new(page_count),
            aggregate,
            agg: None,
            pending_scratch: Vec::new(),
        })
    }

    /// Child path segment (".../%03x/") built manually (one
    /// allocation, no fmt machinery). Empty in aggregate
    /// mode (path column is NULL there — SQLite skips all
    /// path construction when aggregating).
    fn child_path(&self, parent: &str, ci: i64) -> String {
        if self.aggregate {
            return String::new();
        }
        let mut out = String::with_capacity(parent.len() + 8);
        out.push_str(parent);
        push_hex(&mut out, ci as u64, 3);
        out.push('/');
        out
    }

    /// Overflow path segment ("...%03x+%06x").
    fn overflow_path(&self, parent: &str, ci: i64, chain_idx: i64) -> String {
        if self.aggregate {
            return String::new();
        }
        let mut out = String::with_capacity(parent.len() + 10);
        out.push_str(parent);
        push_hex(&mut out, ci as u64, 3);
        out.push('+');
        push_hex(&mut out, chain_idx as u64, 6);
        out
    }

    /// Next row in the requested mode. Aggregate mode folds
    /// each root's per-page rows into one accumulated row
    /// (O(1) extra memory per root); per-page mode streams.
    fn next_row(&mut self) -> Result<Option<DbStatRow>> {
        if !self.aggregate {
            return self.next_page_row();
        }
        loop {
            match self.next_page_row()? {
                Some(row) => match &mut self.agg {
                    None => {
                        self.agg = Some(AggAcc {
                            name: Arc::from(row.name.as_str()),
                            pages: 0,
                            ncell: 0,
                            payload: 0,
                            unused: 0,
                            mx_payload: 0,
                        });
                        self.agg.as_mut().expect("just set").add(&row);
                    }
                    Some(acc) if &*acc.name == row.name.as_str() => {
                        acc.add(&row);
                    }
                    Some(_) => {
                        let done = self.agg.take().expect("agg present");
                        let name = row.name.clone();
                        self.agg = Some(AggAcc {
                            name: Arc::from(name.as_str()),
                            pages: 0,
                            ncell: 0,
                            payload: 0,
                            unused: 0,
                            mx_payload: 0,
                        });
                        self.agg.as_mut().expect("just set").add(&row);
                        return Ok(Some(done.into_row(self.page_size)));
                    }
                },
                None => {
                    return Ok(self.agg.take().map(|acc| acc.into_row(self.page_size)));
                }
            }
        }
    }

    /// Produce the next per-page row, walking pages
    /// incrementally. Memory is O(depth + seen bits), not
    /// O(rows): the cursor streams instead of materializing.
    fn next_page_row(&mut self) -> Result<Option<DbStatRow>> {
        while let Some(frame) = self.stack.pop() {
            if frame.pgno <= 0 {
                continue;
            }
            // Out-of-range page reference (corrupt btree):
            // SQLite emits a 'corrupted' row and continues
            // with other btrees instead of aborting.
            if frame.pgno > self.page_count {
                return Ok(Some(corrupted_row(&frame, self.page_size)));
            }
            if !self.seen.insert(frame.pgno) {
                continue;
            }
            // Unreadable page (e.g. truncated file): emit a
            // 'corrupted' row and keep scanning other btrees
            // instead of aborting the whole query (N7).
            let page_ref = match self.pager.io.block(|| self.pager.read_page(frame.pgno)) {
                Ok((page_ref, completion)) => {
                    if let Some(c) = completion {
                        match self.pager.io.wait_for_completion(c) {
                            Ok(()) => page_ref,
                            Err(_) => {
                                return Ok(Some(corrupted_row(&frame, self.page_size)));
                            }
                        }
                    } else {
                        page_ref
                    }
                }
                Err(_) => return Ok(Some(corrupted_row(&frame, self.page_size))),
            };
            let contents = page_ref.get_contents();
            let data: &[u8] = contents.as_ptr();
            let hdr = if frame.pgno == 1 { 100usize } else { 0usize };

            // Overflow is determined by traversal context, not
            // by the first byte (which is the next-page pointer
            // and collides with btree type bytes for large
            // page numbers).
            if let Some((remaining, chain_idx)) = frame.overflow {
                let Some(next) = be_u32(data, 0) else {
                    return Ok(Some(corrupted_row(&frame, self.page_size)));
                };
                let payload = (self.usable - 4).min(remaining.max(0));
                if next > 0 && remaining - payload > 0 {
                    let base = frame
                        .path
                        .rsplit_once('+')
                        .map(|(b, _)| b)
                        .unwrap_or(frame.path.as_str());
                    self.stack.push(Frame {
                        name: frame.name.clone(),
                        path: if self.aggregate {
                            String::new()
                        } else {
                            let mut p = String::with_capacity(base.len() + 7);
                            p.push_str(base);
                            p.push('+');
                            push_hex(&mut p, (chain_idx + 1) as u64, 6);
                            p
                        },
                        pgno: next,
                        overflow: Some((remaining - payload, chain_idx + 1)),
                        depth: frame.depth,
                    });
                }
                return Ok(Some(DbStatRow {
                    name: frame.name.to_string(),
                    path: if self.aggregate {
                        None
                    } else {
                        Some(frame.path.clone())
                    },
                    pageno: frame.pgno,
                    pagetype: Some("overflow"),
                    ncell: 0,
                    payload,
                    unused: (self.usable - 4 - payload).max(0),
                    mx_payload: 0,
                    pgoffset: Some((frame.pgno - 1) * self.page_size),
                    pgsize: self.page_size,
                }));
            }

            let Some(&ptype) = data.get(hdr) else {
                return Ok(Some(corrupted_row(&frame, self.page_size)));
            };
            let (pagetype, hdr_size, is_table, interior) = match ptype {
                2 => ("internal", 12usize, false, true),
                5 => ("internal", 12usize, true, true),
                10 => ("leaf", 8usize, false, false),
                13 => ("leaf", 8usize, true, false),
                _ => return Ok(Some(corrupted_row(&frame, self.page_size))),
            };
            let (Some(ncell), Some(content_start_raw), Some(frag_byte)) = (
                be_u16(data, hdr + 3),
                be_u16(data, hdr + 5),
                data.get(hdr + 7),
            ) else {
                return Ok(Some(corrupted_row(&frame, self.page_size)));
            };
            let mut content_start = content_start_raw;
            if content_start == 0 {
                content_start = 65536;
            }
            let frag = *frag_byte as i64;
            let unallocated = content_start - (hdr as i64 + hdr_size as i64 + 2 * ncell);
            // Freeblock chain walked up front (independent of
            // cells) so corrupted-row partial stats can include
            // it, matching SQLite's decode order.
            let mut freeblocks: i64 = 0;
            let mut fb = be_u16(data, hdr + 1).unwrap_or(0) as usize;
            let mut fb_corrupt = false;
            {
                let max_steps = data.len() / 4 + 1;
                let mut steps = 0usize;
                while fb != 0 {
                    steps += 1;
                    if steps > max_steps {
                        fb_corrupt = true;
                        break;
                    }
                    let (Some(next), Some(size)) = (be_u16(data, fb), be_u16(data, fb + 2)) else {
                        fb_corrupt = true;
                        break;
                    };
                    if next != 0 && (next as usize) < fb + 4 {
                        fb_corrupt = true;
                        break;
                    }
                    freeblocks = freeblocks.saturating_add(size);
                    fb = next as usize;
                }
            }
            let mut payload: i64 = 0;
            let mut mx_payload: i64 = 0;
            let mut corrupt = false;
            // Frames in emission order (per cell: overflow
            // chain head, then child subtree; rightmost last).
            // Pushed reversed at the end so the LIFO stack pops
            // in SQLite's DFS order. Nothing is pushed until
            // the whole page validates (two-phase: a corrupt
            // page emits one 'corrupted' row and no descent).
            let mut pending: Vec<Frame> = std::mem::take(&mut self.pending_scratch);
            let depth_ok = frame.depth < 32;
            // Empirical SQLite corrupt-interior rules (round-2
            // review): on cell error, discard collected cell
            // subtrees and descend only into the rightmost
            // child (path segment 0); rightmost==0 means no
            // descent at all. Bad interior-index payloads also
            // zero mx_payload on the corrupted row.
            let mut descend_rightmost_only = false;
            let mut payload_corrupt = false;
            if interior {
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let Some(cell_off) = be_u16(data, cell_at).map(|v| v as usize) else {
                        corrupt = true;
                        descend_rightmost_only = true;
                        break;
                    };
                    if cell_off < hdr + hdr_size {
                        corrupt = true;
                        descend_rightmost_only = true;
                        break;
                    }
                    let Some(child) = be_u32(data, cell_off) else {
                        corrupt = true;
                        descend_rightmost_only = true;
                        break;
                    };
                    // Interior index cells carry a payload too;
                    // it may spill to an overflow chain. A bad
                    // payload varint corrupts this page's stats
                    // but must not stop descent: the child
                    // pointer was already read successfully.
                    if !is_table {
                        let parsed = parse_varint(data, cell_off + 4);
                        let Some((p, n1)) = parsed.filter(|(p, _)| (0..=0x7fff_ffff).contains(p))
                        else {
                            corrupt = true;
                            payload_corrupt = true;
                            descend_rightmost_only = true;
                            break;
                        };
                        mx_payload = mx_payload.max(p);
                        let local = local_payload(p, false, self.usable);
                        payload = payload.saturating_add(local);
                        if p > local {
                            let ovf_at = cell_off + 4 + n1 + local as usize;
                            if let Some(ovf) = be_u32(data, ovf_at) {
                                if ovf > 0 && depth_ok {
                                    pending.push(Frame {
                                        name: frame.name.clone(),
                                        path: self.overflow_path(&frame.path, ci, 0),
                                        pgno: ovf,
                                        overflow: Some((p - local, 0)),
                                        depth: frame.depth,
                                    });
                                }
                            }
                        }
                    }
                    if child > 0 && depth_ok {
                        pending.push(Frame {
                            name: frame.name.clone(),
                            path: self.child_path(&frame.path, ci),
                            pgno: child,
                            overflow: None,
                            depth: frame.depth + 1,
                        });
                    }
                }
                {
                    let rightmost = be_u32(data, hdr + 8).unwrap_or(0);
                    if rightmost == 0 {
                        // SQLite: no descent at all.
                        pending.clear();
                    } else if descend_rightmost_only {
                        pending.clear();
                        if depth_ok {
                            pending.push(Frame {
                                name: frame.name.clone(),
                                path: self.child_path(&frame.path, 0),
                                pgno: rightmost,
                                overflow: None,
                                depth: frame.depth + 1,
                            });
                        }
                    } else if depth_ok {
                        pending.push(Frame {
                            name: frame.name.clone(),
                            path: self.child_path(&frame.path, ncell),
                            pgno: rightmost,
                            overflow: None,
                            depth: frame.depth + 1,
                        });
                    }
                }
            } else {
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let Some(pos0) = be_u16(data, cell_at).map(|v| v as usize) else {
                        corrupt = true;
                        break;
                    };
                    if pos0 < hdr + hdr_size {
                        corrupt = true;
                        break;
                    }
                    let Some((p, n1)) = parse_varint(data, pos0) else {
                        corrupt = true;
                        break;
                    };
                    if !(0..=0x7fff_ffff).contains(&p) {
                        corrupt = true;
                        break;
                    }
                    let mut pos = pos0 + n1;
                    if is_table {
                        let Some((_, n2)) = parse_varint(data, pos) else {
                            corrupt = true;
                            break;
                        };
                        pos += n2;
                    }
                    let local = local_payload(p, is_table, self.usable);
                    // dbstat payload counts local payload bytes
                    // only (cell header varints excluded — verified
                    // differentially against SQLite).
                    payload = payload.saturating_add(local);
                    mx_payload = mx_payload.max(p);
                    if p > local {
                        let ovf_at = pos + local as usize;
                        if let Some(ovf) = be_u32(data, ovf_at) {
                            if ovf > 0 && depth_ok {
                                pending.push(Frame {
                                    name: frame.name.clone(),
                                    path: self.overflow_path(&frame.path, ci, 0),
                                    pgno: ovf,
                                    overflow: Some((p - local, 0)),
                                    depth: frame.depth,
                                });
                            }
                        }
                    }
                }
            }
            if corrupt || fb_corrupt {
                // Cell corruption: still descend into already-
                // collected valid children/siblings (SQLite
                // does), then report partial header stats.
                // Freeblock-chain corruption: SQLite zeroes the
                // row and does not descend from this page.
                if fb_corrupt {
                    pending.clear();
                    self.pending_scratch = pending;
                    return Ok(Some(corrupted_row(&frame, self.page_size)));
                }
                while let Some(f) = pending.pop() {
                    self.stack.push(f);
                }
                pending.clear();
                self.pending_scratch = pending;
                return Ok(Some(corrupted_row_stats(
                    &frame,
                    self.page_size,
                    frag + unallocated + freeblocks,
                    if payload_corrupt { 0 } else { mx_payload },
                )));
            }
            while let Some(f) = pending.pop() {
                self.stack.push(f);
            }
            pending.clear();
            self.pending_scratch = pending;
            let unused = frag + unallocated + freeblocks;
            return Ok(Some(DbStatRow {
                name: frame.name.to_string(),
                path: if self.aggregate {
                    None
                } else {
                    Some(frame.path)
                },
                pageno: frame.pgno,
                pagetype: Some(pagetype),
                ncell,
                payload,
                unused,
                mx_payload,
                pgoffset: Some((frame.pgno - 1) * self.page_size),
                pgsize: self.page_size,
            }));
        }
        Ok(None)
    }
}

pub(crate) struct DbStatCursor {
    conn: Arc<Connection>,
    walker: Option<Walker>,
    current: Option<DbStatRow>,
    /// Schema label reported by the hidden `schema` column.
    schema_label: String,
    aggregate: bool,
}

impl DbStatCursor {
    fn new(conn: Arc<Connection>) -> Self {
        Self {
            conn,
            walker: None,
            current: None,
            schema_label: "main".to_string(),
            aggregate: false,
        }
    }
}

impl InternalVirtualTableCursor for DbStatCursor {
    fn filter(&mut self, args: &[Value], _idx_str: Option<String>, idx_num: i32) -> Result<bool> {
        // Decode pushed-down equality args in the fixed
        // priority order assigned by best_index:
        // name (bit 1), schema (bit 2), aggregate (bit 4).
        // Argv conversion follows sqlite3_value_text /
        // sqlite3_value_int semantics (see sqlite_text_arg /
        // sqlite_int_arg): non-text values are converted, not
        // silently dropped; NULL name/schema matches nothing.
        let mut arg_idx = 0usize;
        let name_arg = if idx_num & 1 != 0 {
            let v = sqlite_text_arg(args.get(arg_idx));
            arg_idx += 1;
            v
        } else {
            SqliteArg::Absent
        };
        let schema_arg = if idx_num & 2 != 0 {
            let v = sqlite_text_arg(args.get(arg_idx));
            arg_idx += 1;
            v
        } else {
            SqliteArg::Absent
        };
        self.aggregate = idx_num & 4 != 0 && sqlite_int_arg(args.get(arg_idx)) != 0;
        if matches!(name_arg, SqliteArg::Null) || matches!(schema_arg, SqliteArg::Null) {
            self.walker = None;
            self.current = None;
            return Ok(false);
        }
        // Blob name argv never matches (blob != text under
        // BINARY affinity, and the name constraint is omitted
        // so no engine recheck would catch it): empty result.
        if matches!(name_arg, SqliteArg::Blob(_)) {
            self.walker = None;
            self.current = None;
            return Ok(false);
        }
        let name_filter = match &name_arg {
            SqliteArg::Text(t) => Some(t.clone()),
            _ => None,
        };
        let label_owned;
        let label = match &schema_arg {
            SqliteArg::Text(t) | SqliteArg::Blob(t) => {
                // SQLite treats the schema name as a C string:
                // anything after an embedded NUL is ignored.
                label_owned = t.split('\0').next().unwrap_or("").to_string();
                label_owned.as_str()
            }
            _ => "main",
        };
        // Resolve the requested database (main/temp/attached)
        // like SQLite's statFilter: unknown name -> no rows.
        // Pager and roots are captured here, at filter time,
        // so a rescan after DDL sees a current schema.
        let db_id = match self.conn.get_database_id_by_name(label) {
            Ok(id) => id,
            Err(_) => {
                self.walker = None;
                self.current = None;
                return Ok(false);
            }
        };
        // Canonical schema label: the registered database
        // name for this id (SQLite echoes the canonical name,
        // not the argv spelling).
        self.schema_label = self
            .conn
            .list_all_databases()
            .into_iter()
            .find(|(seq, _, _)| *seq == db_id)
            .map(|(_, name, _)| name)
            .unwrap_or_else(|| label.to_string());
        // MVCC databases keep their live roots in the MVCC
        // store (negative root ids), not in file B-trees;
        // walking the file would silently report a wrong,
        // incomplete picture (and leak internal tables).
        // Fail explicitly instead, like other raw-file tools.
        // Temp databases are exempt (separate file store).
        if db_id != crate::TEMP_DB_ID && self.conn.mvcc_enabled() {
            return Err(crate::LimboError::InternalError(
                "dbstat is not supported for MVCC databases".to_string(),
            ));
        }
        let pager = self.conn.get_pager_from_database_index(&db_id)?;
        let (page_size, header_count) = pager.io.block(|| {
            pager.with_header(|h| (h.page_size.get() as i64, h.database_size.get() as i64))
        })?;
        // Legacy files may carry database_size == 0 ("unset"):
        // fall back to the physical file size like SQLite.
        let page_count = if header_count > 0 {
            header_count
        } else if page_size > 0 {
            (pager.db_file.size().unwrap_or(0) / page_size as u64) as i64
        } else {
            0
        };
        if page_count == 0 {
            // Empty database: SQLite returns zero rows (it
            // checks the page count before touching page 1).
            self.walker = None;
            self.current = None;
            return Ok(false);
        }
        let mut walker = Walker::new(
            pager,
            page_size,
            page_count,
            self.aggregate,
            name_filter.as_deref(),
            idx_num & 8 != 0,
        )?;
        self.current = walker.next_row()?;
        self.walker = Some(walker);
        Ok(self.current.is_some())
    }

    fn next(&mut self) -> Result<bool> {
        let Some(walker) = self.walker.as_mut() else {
            return Ok(false);
        };
        self.current = walker.next_row()?;
        Ok(self.current.is_some())
    }

    fn column(&self, column: usize) -> Result<Value> {
        let Some(row) = &self.current else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::from_text(row.name.clone()),
            1 => row
                .path
                .clone()
                .map(Value::from_text)
                .unwrap_or(Value::Null),
            2 => Value::from_i64(row.pageno),
            3 => row.pagetype.map(Value::from_text).unwrap_or(Value::Null),
            4 => Value::from_i64(row.ncell),
            5 => Value::from_i64(row.payload),
            6 => Value::from_i64(row.unused),
            7 => Value::from_i64(row.mx_payload),
            8 => row.pgoffset.map(Value::from_i64).unwrap_or(Value::Null),
            9 => Value::from_i64(row.pgsize),
            10 => Value::from_text(self.schema_label.clone()),
            11 => Value::from_i64(self.aggregate as i64),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> i64 {
        self.current.as_ref().map(|r| r.pageno).unwrap_or(0)
    }
}

/// Tri-state of a pushed-down argv (SQLite value conversion):
/// absent constraint, NULL value (matches nothing), or the
/// text form of the value.
enum SqliteArg {
    Absent,
    Null,
    Text(String),
    /// Blob argv: converts to text for schema resolution
    /// (SQLite uses the bytes as the database name), but does
    /// NOT match name= (blob != text under BINARY affinity).
    Blob(String),
}

/// `sqlite3_value_text` analogue: integers render decimal,
/// floats render SQLite-style (integral floats keep ".0"),
/// blobs are read as text (lossy), NULL stays distinct.
fn sqlite_text_arg(v: Option<&Value>) -> SqliteArg {
    match v {
        None | Some(Value::Null) => SqliteArg::Null,
        Some(Value::Text(t)) => SqliteArg::Text(t.as_str().to_string()),
        Some(Value::Numeric(crate::numeric::Numeric::Integer(i))) => SqliteArg::Text(i.to_string()),
        Some(Value::Numeric(crate::numeric::Numeric::Float(f))) => {
            // SQLite's own float-to-text rendering (CAST agrees):
            // Rust Display differs (1e20 -> "1000...0", inf -> "inf").
            SqliteArg::Text(crate::numeric::format_float(f64::from(*f)))
        }
        Some(Value::Blob(b)) => SqliteArg::Blob(String::from_utf8_lossy(b).into_owned()),
    }
}

/// `sqlite3_value_int` analogue: numeric truncates, text
/// parses a leading sign+digits prefix (junk suffix ignored,
/// no digits -> 0), blob reads as text first, NULL -> 0.
fn sqlite_int_arg(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Numeric(crate::numeric::Numeric::Integer(i))) => *i,
        Some(Value::Numeric(crate::numeric::Numeric::Float(f))) => f64::from(*f) as i64,
        Some(Value::Text(t)) => parse_sqlite_int_prefix(t.as_str()),
        Some(Value::Blob(b)) => parse_sqlite_int_prefix(&String::from_utf8_lossy(b)),
        _ => 0,
    }
}

fn parse_sqlite_int_prefix(s: &str) -> i64 {
    let s = s.trim_start();
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1i64, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1, r)
    } else {
        (1, s)
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return 0;
    }
    sign * digits.parse::<i64>().unwrap_or(i64::MAX / 2)
}

fn scan_schema_roots(
    pager: &Arc<Pager>,
    usable: i64,
    name_filter: Option<&str>,
) -> Result<Vec<(String, i64)>> {
    use crate::storage::pager::PageRef;
    struct RFrame {
        pgno: i64,
        page: Option<PageRef>,
        entered: bool,
        next_child: i64,
    }
    let mut roots: Vec<(String, i64)> = Vec::new();
    let mut seen_roots: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // Page 1 itself is the sqlite_schema root row.
    if name_filter.is_none_or(|f| f == "sqlite_schema") {
        seen_roots.insert(1);
        roots.push(("sqlite_schema".to_string(), 1));
    }
    let mut stack: Vec<RFrame> = vec![RFrame {
        pgno: 1,
        page: None,
        entered: false,
        next_child: 0,
    }];
    while let Some(frame) = stack.last_mut() {
        if !frame.entered {
            frame.entered = true;
            let pgno = frame.pgno;
            let page = read_page_sync(pager, pgno)?;
            let hdr = if pgno == 1 { 100usize } else { 0usize };
            let (is_leaf, ncell) = {
                let contents = page.get_contents();
                let data: &[u8] = contents.as_ptr();
                match data.get(hdr) {
                    Some(13) => (true, be_u16(data, hdr + 3).unwrap_or(0)),
                    Some(5) => (false, be_u16(data, hdr + 3).unwrap_or(0)),
                    _ => (false, -1),
                }
            };
            frame.page = Some(page);
            if is_leaf {
                let page = frame.page.as_ref().expect("page set");
                let contents = page.get_contents();
                let data: &[u8] = contents.as_ptr();
                for ci in 0..ncell {
                    let cell_at = hdr + 8 + (ci as usize) * 2;
                    let Some(cell_off) = be_u16(data, cell_at).map(|v| v as usize) else {
                        break;
                    };
                    if let Some((name, rootpage)) =
                        parse_schema_record(pager, usable, data, cell_off)
                    {
                        let name_ok = name_filter.is_none_or(|f| name == f);
                        if rootpage > 0 && name_ok && seen_roots.insert(rootpage) {
                            roots.push((name, rootpage));
                        }
                    }
                }
                stack.pop();
                continue;
            }
            if ncell < 0 {
                // Unexpected page type in schema tree: stop
                // descending this subtree (roots so far kept).
                stack.pop();
                continue;
            }
        }
        // Interior: descend to next child in order.
        let (child, ncell) = {
            let page = frame.page.as_ref().expect("page set");
            let contents = page.get_contents();
            let data: &[u8] = contents.as_ptr();
            let hdr = if frame.pgno == 1 { 100usize } else { 0usize };
            let ncell = be_u16(data, hdr + 3).unwrap_or(0);
            let idx = frame.next_child;
            let child = if idx < ncell {
                let cell_at = hdr + 12 + (idx as usize) * 2;
                be_u16(data, cell_at)
                    .and_then(|off| be_u32(data, off as usize))
                    .unwrap_or(0)
            } else {
                be_u32(data, hdr + 8).unwrap_or(0)
            };
            (child, ncell)
        };
        frame.next_child += 1;
        let done = frame.next_child > ncell;
        let pushed = child > 0 && stack.len() < 64;
        if pushed {
            stack.push(RFrame {
                pgno: child,
                page: None,
                entered: false,
                next_child: 0,
            });
        }
        if done {
            // Remove the parent frame (now beneath the child
            // just pushed, or on top when no child was pushed
            // — e.g. the rightmost pointer was 0). The child
            // computed above, including the rightmost pointer
            // at idx == ncell, must be visited (N1 regression).
            if pushed {
                stack.remove(stack.len() - 2);
            } else {
                stack.pop();
            }
        }
    }
    Ok(roots)
}

fn read_page_sync(pager: &Pager, pgno: i64) -> Result<crate::storage::pager::PageRef> {
    let (page_ref, completion) = pager.io.block(|| pager.read_page(pgno))?;
    if let Some(c) = completion {
        pager.io.wait_for_completion(c)?;
    }
    Ok(page_ref)
}

/// Parse one sqlite_schema record at `cell_off` (table-leaf
/// cell): columns (type, name, tbl_name, rootpage, sql).
/// Follows the overflow chain if the record spills (bounded
/// assembly). Returns (name, rootpage) or None when the
/// record is unreadable/corrupt.
fn parse_schema_record(
    pager: &Arc<Pager>,
    usable: i64,
    data: &[u8],
    cell_off: usize,
) -> Option<(String, i64)> {
    let (pay, n1) = parse_varint(data, cell_off)?;
    if !(0..=0x7fff_ffff).contains(&pay) {
        return None;
    }
    let (_, n2) = parse_varint(data, cell_off + n1)?;
    let start = cell_off + n1 + n2;
    let local = local_payload(pay, true, usable) as usize;
    let mut buf: Vec<u8> = data.get(start..start + local)?.to_vec();
    if (pay as usize) > local {
        buf.reserve(pay as usize - local);
        let mut ovf = be_u32(data, start + local)?;
        let mut remaining = pay as usize - local;
        while remaining > 0 && ovf > 0 && buf.len() <= (16 << 20) {
            let page = read_page_sync(pager, ovf).ok()?;
            let contents = page.get_contents();
            let d: &[u8] = contents.as_ptr();
            let next = be_u32(d, 0)?;
            let take = ((usable - 4).max(0) as usize).min(remaining);
            buf.extend_from_slice(d.get(4..4 + take)?);
            remaining -= take;
            ovf = next;
        }
        if remaining > 0 {
            return None;
        }
    }
    // Record header: varint header length, then serial types.
    let (hdr_len, hn) = parse_varint(&buf, 0)?;
    if hdr_len < 0 || hdr_len as usize > buf.len() {
        return None;
    }
    let hdr_len = hdr_len as usize;
    let mut types: Vec<i64> = Vec::new();
    let mut pos = hn;
    while pos < hdr_len {
        let (t, n) = parse_varint(&buf, pos)?;
        types.push(t);
        pos += n;
    }
    if types.len() < 4 {
        return None;
    }
    let mut off = hdr_len;
    let mut name: Option<String> = None;
    let mut rootpage: Option<i64> = None;
    for (idx, &t) in types.iter().enumerate() {
        let len = serial_len(t)?;
        let slice = buf.get(off..off + len)?;
        if idx == 1 {
            name = Some(String::from_utf8_lossy(slice).into_owned());
        } else if idx == 3 {
            rootpage = Some(decode_int(slice, t));
        }
        off += len;
    }
    match (name, rootpage) {
        (Some(name), Some(rootpage)) => Some((name, rootpage)),
        _ => None,
    }
}

fn serial_len(t: i64) -> Option<usize> {
    Some(match t {
        0 | 8 | 9 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        t if t >= 12 && t % 2 == 0 => ((t - 12) / 2) as usize,
        t if t >= 13 => ((t - 13) / 2) as usize,
        _ => return None,
    })
}

fn decode_int(slice: &[u8], t: i64) -> i64 {
    match t {
        8 => 0,
        9 => 1,
        _ => {
            let mut v: i64 = 0;
            for &b in slice {
                v = (v << 8) | b as i64;
            }
            // Sign-extend from the encoded width.
            let bits = (slice.len() * 8) as u32;
            if bits > 0 && bits < 64 && (v >> (bits - 1)) & 1 == 1 {
                v -= 1i64 << bits;
            }
            v
        }
    }
}

/// Checked big-endian reads: `None` on out-of-bounds (corrupt
/// page) instead of panicking.
fn be_u16(data: &[u8], at: usize) -> Option<i64> {
    let s = data.get(at..at + 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]) as i64)
}

fn be_u32(data: &[u8], at: usize) -> Option<i64> {
    let s = data.get(at..at + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as i64)
}

/// SQLite varint: big-endian 7-bit groups, up to 9 bytes.
/// Returns (value, bytes consumed), or `None` if the varint
/// runs past the end of the page image.
fn parse_varint(data: &[u8], mut at: usize) -> Option<(i64, usize)> {
    let mut v: i64 = 0;
    let mut n = 0usize;
    loop {
        let b = *data.get(at)?;
        at += 1;
        n += 1;
        if n == 9 {
            v = (v << 8) | b as i64;
            break;
        }
        v = (v << 7) | (b & 0x7f) as i64;
        if b & 0x80 == 0 {
            break;
        }
    }
    Some((v, n))
}

/// Bytes of payload stored locally on the page for a cell whose
/// full payload is `p` bytes (SQLite leaf-page spill rules).
fn local_payload(p: i64, is_table: bool, usable: i64) -> i64 {
    let x = if is_table {
        usable - 35
    } else {
        ((usable - 12) * 64 / 255) - 23
    };
    if p <= x {
        return p;
    }
    let m = ((usable - 12) * 32 / 255) - 23;
    let k = m + (p - m) % (usable - 4);
    if k <= x {
        k
    } else {
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_checked_bounds() {
        assert_eq!(parse_varint(&[0x01], 0), Some((1, 1)));
        assert_eq!(parse_varint(&[0x81, 0x00], 0), Some((128, 2)));
        // Truncated varint must be rejected, not panic.
        assert_eq!(parse_varint(&[0x81], 0), None);
        assert_eq!(parse_varint(&[], 0), None);
        assert_eq!(parse_varint(&[0x01], 5), None);
    }

    #[test]
    fn be_reads_checked_bounds() {
        let data = [0u8, 1, 0, 2];
        assert_eq!(be_u16(&data, 0), Some(1));
        assert_eq!(be_u16(&data, 3), None);
        assert_eq!(be_u32(&data, 0), Some(65538));
        assert_eq!(be_u32(&data, 1), None);
    }

    #[test]
    fn local_payload_spill_rules() {
        // Table leaf, usable 4096: X = 4061.
        assert_eq!(local_payload(100, true, 4096), 100);
        assert_eq!(local_payload(4061, true, 4096), 4061);
        let local = local_payload(10005, true, 4096);
        assert!(local > 0 && local < 10005);
    }
}
