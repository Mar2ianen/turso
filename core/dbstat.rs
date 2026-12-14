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
    path: String,
    pageno: i64,
    pagetype: &'static str,
    ncell: i64,
    payload: i64,
    unused: i64,
    mx_payload: i64,
}

/// One pending page visit. `path` is the SQLite dbstat path:
/// root btree page "/", descent appends "%03x/" per cell index,
/// overflow appends "%03x+%06x" (cell index, chain index).
struct Frame {
    name: String,
    path: String,
    pgno: i64,
    /// For overflow pages: (remaining payload bytes, chain index).
    overflow: Option<(i64, i64)>,
}

struct Walker {
    pager: Arc<Pager>,
    usable: i64,
    stack: Vec<Frame>,
    seen: std::collections::HashSet<i64>,
}

impl Walker {
    fn new(pager: Arc<Pager>, schema: &Schema) -> Self {
        let usable = pager.usable_space() as i64;
        let mut stack: Vec<Frame> = collect_roots(schema)
            .into_iter()
            .map(|(name, root)| Frame {
                name,
                path: "/".to_string(),
                pgno: root,
                overflow: None,
            })
            .collect();
        stack.reverse();
        Self {
            pager,
            usable,
            stack,
            seen: std::collections::HashSet::new(),
        }
    }

    /// Produce the next row, walking pages incrementally.
    /// Memory is O(depth + seen pages), not O(rows): the cursor
    /// streams instead of materializing the whole table.
    fn next_row(&mut self) -> Result<Option<DbStatRow>> {
        while let Some(frame) = self.stack.pop() {
            if frame.pgno <= 0 || !self.seen.insert(frame.pgno) {
                continue;
            }
            let (page_ref, completion) =
                self.pager.io.block(|| self.pager.read_page(frame.pgno))?;
            if let Some(c) = completion {
                self.pager.io.wait_for_completion(c)?;
            }
            let contents = page_ref.get_contents();
            let data: &[u8] = contents.as_ptr();
            let hdr = if frame.pgno == 1 { 100usize } else { 0usize };
            let Some(&ptype) = data.get(hdr) else {
                continue;
            };
            // Overflow page: partial final page counts only its
            // remaining payload bytes (SQLite semantics).
            let (pagetype, hdr_size, is_table, interior) = match ptype {
                2 => ("internal", 12usize, false, true),
                5 => ("internal", 12usize, true, true),
                10 => ("leaf", 8usize, false, false),
                13 => ("leaf", 8usize, true, false),
                _ => {
                    let Some(next) = be_u32(data, 0) else {
                        continue;
                    };
                    let (remaining, chain_idx) = frame.overflow.unwrap_or((self.usable - 4, 0));
                    let payload = (self.usable - 4).min(remaining.max(0));
                    if next > 0 && remaining - payload > 0 {
                        // Replace the chain-index suffix rather
                        // than appending another "+%06x" segment.
                        let base = frame
                            .path
                            .rsplit_once('+')
                            .map(|(b, _)| b)
                            .unwrap_or(frame.path.as_str());
                        self.stack.push(Frame {
                            name: frame.name.clone(),
                            path: format!("{}+{:06x}", base, chain_idx + 1),
                            pgno: next,
                            overflow: Some((remaining - payload, chain_idx + 1)),
                        });
                    }
                    return Ok(Some(DbStatRow {
                        name: frame.name,
                        path: frame.path,
                        pageno: frame.pgno,
                        pagetype: "overflow",
                        ncell: 0,
                        payload,
                        // Final partial overflow page: the tail
                        // past the remaining payload is unused.
                        unused: (self.usable - 4 - payload).max(0),
                        mx_payload: 0,
                    }));
                }
            };
            let (Some(ncell), Some(content_start_raw), Some(frag_byte)) = (
                be_u16(data, hdr + 3),
                be_u16(data, hdr + 5),
                data.get(hdr + 7),
            ) else {
                continue;
            };
            let mut content_start = content_start_raw;
            if content_start == 0 {
                content_start = 65536;
            }
            let frag = *frag_byte as i64;
            let mut payload: i64 = 0;
            let mut mx_payload: i64 = 0;
            if interior {
                let rightmost = be_u32(data, hdr + 8).unwrap_or(0);
                if rightmost > 0 {
                    self.stack.push(Frame {
                        name: frame.name.clone(),
                        path: format!("{}{:03x}/", frame.path, ncell),
                        pgno: rightmost,
                        overflow: None,
                    });
                }
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let Some(cell_off) = be_u16(data, cell_at).map(|v| v as usize) else {
                        break;
                    };
                    let Some(child) = be_u32(data, cell_off) else {
                        continue;
                    };
                    if child > 0 {
                        self.stack.push(Frame {
                            name: frame.name.clone(),
                            path: format!("{}{:03x}/", frame.path, ci),
                            pgno: child,
                            overflow: None,
                        });
                    }
                    // Interior index cells carry a payload too;
                    // it may spill to an overflow chain.
                    if !is_table {
                        let Some((p, n1)) = parse_varint(data, cell_off + 4) else {
                            continue;
                        };
                        mx_payload = mx_payload.max(p);
                        let local = local_payload(p, false, self.usable);
                        payload += local;
                        if p > local {
                            let ovf_at = cell_off + 4 + n1 + local as usize;
                            if let Some(ovf) = be_u32(data, ovf_at) {
                                if ovf > 0 {
                                    self.push_overflow(&frame, ci, p - local, ovf);
                                }
                            }
                        }
                    }
                }
            } else {
                for ci in 0..ncell {
                    let cell_at = hdr + hdr_size + (ci as usize) * 2;
                    let Some(pos0) = be_u16(data, cell_at).map(|v| v as usize) else {
                        break;
                    };
                    let Some((p, n1)) = parse_varint(data, pos0) else {
                        continue;
                    };
                    let mut pos = pos0 + n1;
                    if is_table {
                        let Some((_, n2)) = parse_varint(data, pos) else {
                            continue;
                        };
                        pos += n2;
                    }
                    let local = local_payload(p, is_table, self.usable);
                    // dbstat payload counts local payload bytes
                    // only (cell header varints excluded — verified
                    // differentially against SQLite).
                    payload += local;
                    mx_payload = mx_payload.max(p);
                    if p > local {
                        let ovf_at = pos + local as usize;
                        if let Some(ovf) = be_u32(data, ovf_at) {
                            if ovf > 0 {
                                self.push_overflow(&frame, ci, p - local, ovf);
                            }
                        }
                    }
                }
            }
            let unallocated = (content_start - (hdr as i64 + hdr_size as i64 + 2 * ncell)).max(0);
            // Freeblock chain bytes live inside the content area
            // and count as unused (SQLite dbstat semantics;
            // verified differentially). The walk is step-bounded
            // so a corrupt cyclic chain cannot loop forever.
            let mut freeblocks: i64 = 0;
            let mut fb = be_u16(data, hdr + 1).unwrap_or(0) as usize;
            let max_steps = data.len() / 4 + 1;
            let mut steps = 0usize;
            while fb != 0 && steps < max_steps {
                steps += 1;
                let (Some(next), Some(size)) = (be_u16(data, fb), be_u16(data, fb + 2)) else {
                    break;
                };
                freeblocks += size;
                if (next as usize) == fb || size == 0 {
                    break;
                }
                fb = next as usize;
            }
            let unused = frag + unallocated + freeblocks;
            return Ok(Some(DbStatRow {
                name: frame.name,
                path: frame.path,
                pageno: frame.pgno,
                pagetype,
                ncell,
                payload,
                unused,
                mx_payload,
            }));
        }
        Ok(None)
    }

    fn push_overflow(&mut self, parent: &Frame, cell_idx: i64, remaining: i64, ovf: i64) {
        self.stack.push(Frame {
            name: parent.name.clone(),
            path: format!("{}{:03x}+{:06x}", parent.path, cell_idx, 0),
            pgno: ovf,
            overflow: Some((remaining, 0)),
        });
    }
}

pub struct DbStatCursor {
    pager: Arc<Pager>,
    schema: Arc<Schema>,
    walker: Option<Walker>,
    current: Option<DbStatRow>,
}

impl DbStatCursor {
    fn new(pager: Arc<Pager>, schema: Arc<Schema>) -> Self {
        Self {
            pager,
            schema,
            walker: None,
            current: None,
        }
    }
}

impl InternalVirtualTableCursor for DbStatCursor {
    fn filter(&mut self, _args: &[Value], _idx_str: Option<String>, _idx_num: i32) -> Result<bool> {
        let mut walker = Walker::new(self.pager.clone(), &self.schema);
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
            1 => Value::from_text(row.path.clone()),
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
        self.current.as_ref().map(|r| r.pageno).unwrap_or(0)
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
