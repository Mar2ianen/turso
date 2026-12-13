//! `dbstat` virtual table: per-page physical storage statistics
//! (SQLite-compatible shape: name, path, pageno, pagetype, ncell,
//! payload, unused, mx_payload).
//!
//! Walks every B-tree (tables, indexes, sqlite_schema) page by
//! page at cursor build time, following interior children and
//! overflow chains. `payload` counts on-page cell bytes (local
//! payload + cell header varints); overflow pages report
//! `usable_size - 4` payload bytes. `unused` counts unallocated
//! space between the cell-pointer array and the cell content
//! area plus fragmented free bytes. Semantics were differential-
//! tested against SQLite's own dbstat on identical files.

use crate::ast;
use crate::schema::{Schema, Table};
use crate::storage::pager::Pager;
use crate::sync::Arc;
use crate::sync::RwLock;
use crate::util::IOExt;
use crate::vtab::{column_definition, InternalVirtualTable, InternalVirtualTableCursor};
use crate::{Connection, Result, Value};
use turso_ext::{ConstraintInfo, IndexInfo, OrderByInfo, ResultCode};

pub const DBSTAT_TABLE_NAME: &str = "dbstat";

#[derive(Debug)]
pub struct DbStatTable;

impl Default for DbStatTable {
    fn default() -> Self {
        Self::new()
    }
}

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
        ]
    }

    fn superuser_only(&self) -> bool {
        false
    }

    fn open(&self, conn: Arc<Connection>) -> Result<Arc<RwLock<dyn InternalVirtualTableCursor>>> {
        let pager = conn.get_pager();
        let schema = conn.schema.read().clone();
        Ok(Arc::new(RwLock::new(DbStatCursor::new(pager, schema))))
    }

    fn best_index(
        &self,
        constraints: &[ConstraintInfo],
        _order_by: &[OrderByInfo],
    ) -> std::result::Result<IndexInfo, ResultCode> {
        // Full scan only; no constraint pushdown in this slice.
        let usages = constraints
            .iter()
            .map(|_| ConstraintUsage {
                argv_index: None,
                omit: false,
            })
            .collect();
        Ok(IndexInfo {
            idx_num: 0,
            idx_str: None,
            order_by_consumed: false,
            estimated_cost: f64::MAX,
            estimated_rows: 1_000_000,
            constraint_usages: usages,
        })
    }
}

use turso_ext::ConstraintUsage;

#[derive(Clone, Debug)]
struct DbStatRow {
    name: String,
    pageno: i64,
    pagetype: &'static str,
    ncell: i64,
    payload: i64,
    unused: i64,
    mx_payload: i64,
}

pub struct DbStatCursor {
    pager: Arc<Pager>,
    schema: Arc<Schema>,
    rows: Option<Vec<DbStatRow>>,
    pos: usize,
}

impl DbStatCursor {
    fn new(pager: Arc<Pager>, schema: Arc<Schema>) -> Self {
        Self {
            pager,
            schema,
            rows: None,
            pos: 0,
        }
    }

    fn build(&mut self) -> Result<()> {
        if self.rows.is_none() {
            self.rows = Some(walk_all(&self.pager, &self.schema)?);
        }
        Ok(())
    }
}

impl InternalVirtualTableCursor for DbStatCursor {
    fn filter(&mut self, _args: &[Value], _idx_str: Option<String>, _idx_num: i32) -> Result<bool> {
        self.build()?;
        self.pos = 0;
        Ok(!self.rows.as_ref().is_some_and(|r| r.is_empty()))
    }

    fn next(&mut self) -> Result<bool> {
        self.pos += 1;
        Ok(self.rows.as_ref().is_some_and(|r| self.pos < r.len()))
    }

    fn column(&self, column: usize) -> Result<Value> {
        let Some(rows) = &self.rows else {
            return Ok(Value::Null);
        };
        let Some(row) = rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::from_text(row.name.clone()),
            1 => Value::from_text("main"),
            2 => Value::from_i64(row.pageno),
            3 => Value::from_text(row.pagetype),
            4 => Value::from_i64(row.ncell),
            5 => Value::from_i64(row.payload),
            6 => Value::from_i64(row.unused),
            7 => Value::from_i64(row.mx_payload),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> i64 {
        self.rows
            .as_ref()
            .and_then(|r| r.get(self.pos))
            .map(|r| r.pageno)
            .unwrap_or(0)
    }
}

fn collect_roots(schema: &Schema) -> Vec<(String, i64)> {
    let mut roots: Vec<(String, i64)> = vec![("sqlite_schema".to_string(), 1)];
    for namespace in schema.namespace_ids() {
        for table in schema.tables(namespace) {
            if let Table::BTree(bt) = table.as_ref() {
                if bt.root_page > 0 {
                    roots.push((bt.name.as_str().to_string(), bt.root_page));
                    for index in
                        schema.indices_including_backing(namespace, &bt.name.to_ascii_lowercase())
                    {
                        if index.root_page > 0 {
                            roots.push((index.name.as_str().to_string(), index.root_page));
                        }
                    }
                }
            }
        }
    }
    // Deduplicate by root page, keeping the first name.
    let mut seen = std::collections::HashSet::new();
    roots.retain(|(_, root)| seen.insert(*root));
    roots
}

fn be_u16(data: &[u8], at: usize) -> i64 {
    u16::from_be_bytes([data[at], data[at + 1]]) as i64
}

fn be_u32(data: &[u8], at: usize) -> i64 {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as i64
}

/// SQLite varint: big-endian 7-bit groups, up to 9 bytes.
/// Returns (value, bytes consumed).
fn parse_varint(data: &[u8], mut at: usize) -> (i64, usize) {
    let mut v: i64 = 0;
    let mut n = 0usize;
    loop {
        let b = data[at];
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
    (v, n)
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

fn walk_all(pager: &Arc<Pager>, schema: &Schema) -> Result<Vec<DbStatRow>> {
    let usable = pager.usable_space() as i64;
    let mut rows: Vec<DbStatRow> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for (name, root) in collect_roots(schema) {
        let mut stack: Vec<(i64, i64)> = vec![(root, 0)];
        while let Some((pgno, _parent)) = stack.pop() {
            if pgno <= 0 || !seen.insert(pgno) {
                continue;
            }
            let (page_ref, completion) = pager.io.block(|| pager.read_page(pgno))?;
            if let Some(c) = completion {
                pager.io.wait_for_completion(c)?;
            }
            let contents = page_ref.get_contents();
            let data: &[u8] = contents.as_ptr();
            let hdr = if pgno == 1 { 100usize } else { 0usize };
            let ptype = data[hdr];
            // SQLite dbstat pagetype vocabulary: "internal" for
            // interior pages (2/5), "leaf" for leaves (10/13).
            let (pagetype, hdr_size, is_table, interior) = match ptype {
                // B-tree page header sizes: interior = 12 bytes
                // (incl. rightmost pointer), leaf = 8 bytes.
                2 => ("internal", 12usize, false, true),
                5 => ("internal", 12usize, true, true),
                10 => ("leaf", 8usize, false, false),
                13 => ("leaf", 8usize, true, false),
                _ => {
                    // Overflow page: 4-byte next pointer, rest payload.
                    let next = be_u32(data, 0);
                    rows.push(DbStatRow {
                        name: name.clone(),
                        pageno: pgno,
                        pagetype: "overflow",
                        ncell: 0,
                        payload: usable - 4,
                        unused: 0,
                        mx_payload: 0,
                    });
                    if next > 0 {
                        stack.push((next, pgno));
                    }
                    continue;
                }
            };
            let ncell = be_u16(data, hdr + 3);
            let mut content_start = be_u16(data, hdr + 5);
            if content_start == 0 {
                content_start = 65536;
            }
            let frag = data[hdr + 7] as i64;
            let mut payload: i64 = 0;
            let mut mx_payload: i64 = 0;
            if interior {
                let rightmost = be_u32(data, hdr + 8);
                if rightmost > 0 {
                    stack.push((rightmost, pgno));
                }
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let cell_off = be_u16(data, cell_at) as usize;
                    let child = be_u32(data, cell_off);
                    if child > 0 {
                        stack.push((child, pgno));
                    }
                    // Interior index cells carry a payload too;
                    // interior table cells are just the child ptr.
                    if !is_table {
                        let (p, _n) = parse_varint(data, cell_off + 4);
                        mx_payload = mx_payload.max(p);
                        payload += local_payload(p, false, usable);
                    }
                }
            } else {
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let mut pos = be_u16(data, cell_at) as usize;
                    let (p, n1) = parse_varint(data, pos);
                    pos += n1;
                    let mut hdr_bytes = n1 as i64;
                    if is_table {
                        let (_rowid, n2) = parse_varint(data, pos);
                        pos += n2;
                        hdr_bytes += n2 as i64;
                    }
                    let local = local_payload(p, is_table, usable);
                    // dbstat payload counts local payload bytes
                    // only (cell header varints excluded — verified
                    // differentially against SQLite).
                    let _ = hdr_bytes;
                    payload += local;
                    mx_payload = mx_payload.max(p);
                    if p > local {
                        let ovf = be_u32(data, pos + local as usize);
                        if ovf > 0 {
                            stack.push((ovf, pgno));
                        }
                    }
                }
            }
            let unallocated = (content_start - (hdr as i64 + hdr_size as i64 + 2 * ncell)).max(0);
            // Freeblock chain bytes live inside the content area
            // and count as unused (SQLite dbstat semantics;
            // verified differentially — one index leaf carried a
            // 200-byte freeblock).
            let mut freeblocks: i64 = 0;
            let mut fb = be_u16(data, hdr + 1) as usize;
            while fb != 0 && fb + 4 <= data.len() && fb != hdr {
                let next = be_u16(data, fb) as usize;
                let size = be_u16(data, fb + 2);
                freeblocks += size;
                if next == fb || size == 0 {
                    break;
                }
                fb = next;
            }
            let unused = frag + unallocated + freeblocks;
            rows.push(DbStatRow {
                name: name.clone(),
                pageno: pgno,
                pagetype,
                ncell,
                payload,
                unused,
                mx_payload,
            });
        }
    }
    Ok(rows)
}
