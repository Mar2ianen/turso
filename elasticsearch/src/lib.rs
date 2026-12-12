//! Experimental Elasticsearch-compatible HTTP frontend over Turso
//! (T19 slice 1, opt-in component — not a default workspace member).
//!
//! Translates a narrow Elasticsearch subset (index CRUD, bulk,
//! mappings whitelist, `_search` with match_all/match/term/bool(must,
//! filter, must_not)/range/query_string-subset/sort/from-size and
//! exact `knn`) into parameterized SQL over turso_core: FTS
//! index-method BM25 and the exact `toy_vector_dense` pattern.
//! Everything else is an explicit ES-shaped error, never a silent
//! substitution. Deviations from Elasticsearch (atomic bulk,
//! whole-document FTS field semantics, Tantivy BM25 scores,
//! single-level aggregations only, no highlight/fuzzy in slice 1)
//! are documented in
//! `docs/manual.md` and `fork-work/reports/T19-elasticsearch-frontend.md`.

use std::num::NonZero;
use std::sync::Arc;

use serde_json::{json, Map, Value as Json};
use turso_core::{Connection, Value};

pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_WINDOW: i64 = 10_000;

type Resp = (u16, Json);

fn err(status: u16, ty: &str, reason: impl Into<String>) -> Resp {
    (
        status,
        json!({"error": {"type": ty, "reason": reason.into()}, "status": status}),
    )
}

fn parsing(reason: impl Into<String>) -> Resp {
    err(400, "parsing_exception", reason)
}

fn internal(reason: impl Into<String>) -> Resp {
    err(500, "internal_server_error", reason)
}

fn not_found_index(name: &str) -> Resp {
    err(
        404,
        "index_not_found_exception",
        format!("no such index [{name}]"),
    )
}

/// Validate an ES index name for use as a table suffix.
fn valid_index_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with("sqlite_")
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-'
        })
}

fn table_name(index: &str) -> String {
    format!("es_{index}")
}

fn json_path(field: &str) -> Result<String, Resp> {
    if field.is_empty()
        || !field.split('.').all(|seg| {
            !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return Err(parsing(format!("unsupported field name [{field}]")));
    }
    Ok(format!("$.{field}"))
}

fn exec(conn: &Arc<Connection>, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Resp> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| internal(format!("prepare failed: {e}")))?;
    for (i, p) in params.iter().enumerate() {
        stmt.bind_at(NonZero::new(i + 1).unwrap(), p.clone())
            .map_err(|e| internal(format!("bind failed: {e}")))?;
    }
    stmt.run_collect_rows()
        .map_err(|e| internal(format!("execute failed: {e}")))
}

fn exec_ok(conn: &Arc<Connection>, sql: &str, params: &[Value]) -> Result<(), Resp> {
    exec(conn, sql, params).map(|_| ())
}

fn json_to_core(v: &Json) -> Result<Value, Resp> {
    Ok(match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::from_i64(if *b { 1 } else { 0 }),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from_i64(i)
            } else if let Some(u) = n.as_u64() {
                Value::from_i64(u as i64)
            } else {
                Value::from_f64(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        Json::String(s) => Value::build_text(s.clone()),
        _ => return Err(parsing("unsupported parameter value")),
    })
}

fn ensure_meta(conn: &Arc<Connection>) -> Result<(), Resp> {
    exec_ok(
        conn,
        "CREATE TABLE IF NOT EXISTS _es_meta (name TEXT PRIMARY KEY, mapping TEXT NOT NULL)",
        &[],
    )
}

fn get_mapping(conn: &Arc<Connection>, index: &str) -> Result<Option<Map<String, Json>>, Resp> {
    ensure_meta(conn)?;
    let rows = exec(
        conn,
        "SELECT mapping FROM _es_meta WHERE name = ?",
        &[Value::build_text(index.to_string())],
    )?;
    match rows.first() {
        None => Ok(None),
        Some(row) => match &row[0] {
            Value::Text(t) => {
                let parsed: Json = serde_json::from_str(t.as_str())
                    .map_err(|e| internal(format!("stored mapping corrupt: {e}")))?;
                Ok(parsed.as_object().cloned())
            }
            _ => Ok(None),
        },
    }
}

fn dense_field(mapping: &Map<String, Json>) -> Option<String> {
    let props = mapping.get("properties")?.as_object()?;
    for (field, spec) in props {
        if spec.get("type").and_then(|t| t.as_str()) == Some("dense_vector") {
            return Some(field.clone());
        }
    }
    None
}

fn validate_mapping(body: &Json) -> Result<Map<String, Json>, Resp> {
    let mappings = body
        .get("mappings")
        .cloned()
        .unwrap_or_else(|| body.clone());
    let props = mappings
        .get("properties")
        .and_then(|p| p.as_object())
        .ok_or_else(|| parsing("mapping must contain a [properties] object"))?;
    let mut dense_count = 0;
    for (field, spec) in props {
        if spec.get("type").and_then(|t| t.as_str()) == Some("dense_vector") {
            dense_count += 1;
        }
        let ty = spec
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| parsing(format!("mapping field [{field}] missing [type]")))?;
        match ty {
            "text" | "keyword" | "long" | "integer" | "float" | "double" | "boolean"
            | "dense_vector" => {}
            other => {
                return Err(err(
                    400,
                    "mapper_parsing_exception",
                    format!("unsupported mapping type [{other}] for field [{field}]"),
                ))
            }
        }
    }
    if dense_count > 1 {
        return Err(parsing("at most one dense_vector field is supported"));
    }
    Ok(mappings.as_object().cloned().expect("object checked"))
}

fn create_index(conn: &Arc<Connection>, index: &str, mapping: &Map<String, Json>) -> Resp {
    if !valid_index_name(index) {
        return parsing(format!("invalid index name [{index}]"));
    }
    if let Err(r) = ensure_meta(conn) {
        return r;
    }
    let existing = match get_mapping(conn, index) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if existing.is_some() {
        return err(
            400,
            "resource_already_exists_exception",
            format!("index [{index}] already exists"),
        );
    }
    let table = table_name(index);
    let dense = dense_field(mapping);
    let stmts = [
        format!("CREATE TABLE \"{table}\" (id TEXT PRIMARY KEY, doc TEXT NOT NULL, emb BLOB)"),
        format!("CREATE INDEX \"{table}_fts\" ON \"{table}\" USING fts(doc)"),
    ];
    for sql in &stmts {
        if let Err(r) = exec_ok(conn, sql, &[]) {
            return r;
        }
    }
    if dense.is_some() {
        if let Err(r) = exec_ok(
            conn,
            &format!("CREATE INDEX \"{table}_dense\" ON \"{table}\" USING toy_vector_dense(emb)"),
            &[],
        ) {
            return r;
        }
    }
    let mapping_json = Json::Object(mapping.clone()).to_string();
    if let Err(r) = exec_ok(
        conn,
        "INSERT INTO _es_meta (name, mapping) VALUES (?, ?)",
        &[
            Value::build_text(index.to_string()),
            Value::build_text(mapping_json),
        ],
    ) {
        return r;
    }
    (
        200,
        json!({"acknowledged": true, "index": index, "result": "created"}),
    )
}

fn doc_count(conn: &Arc<Connection>, table: &str) -> Result<i64, Resp> {
    let rows = exec(conn, &format!("SELECT count(*) FROM \"{table}\""), &[])?;
    Ok(match &rows[0][0] {
        Value::Numeric(turso_core::Numeric::Integer(i)) => *i,
        _ => 0,
    })
}

/// Extract the dense vector (from the mapping's dense_vector field) as
/// a JSON array string for `vector32(?)`, if the doc carries one.
fn vector_param(doc: &Json, mapping: &Map<String, Json>) -> Result<Option<Value>, Resp> {
    let Some(field) = dense_field(mapping) else {
        return Ok(None);
    };
    let arr = doc
        .get(&field)
        .ok_or_else(|| parsing(format!("missing dense_vector field [{field}]")))?;
    let arr = arr
        .as_array()
        .ok_or_else(|| parsing(format!("dense_vector field [{field}] must be an array")))?;
    if arr.iter().any(|v| !v.is_number()) {
        return Err(parsing("dense_vector elements must be numbers"));
    }
    Ok(Some(Value::build_text(
        Json::Array(arr.clone()).to_string(),
    )))
}

fn put_doc(
    conn: &Arc<Connection>,
    index: &str,
    mapping: &Map<String, Json>,
    id: &str,
    doc: &Json,
    create_only: bool,
) -> Result<(), Resp> {
    if !doc.is_object() {
        return Err(parsing("document must be a JSON object"));
    }
    let table = table_name(index);
    let doc_text = doc.to_string();
    let emb = vector_param(doc, mapping)?;
    if create_only {
        let exists = exec(
            conn,
            &format!("SELECT 1 FROM \"{table}\" WHERE id = ?"),
            &[Value::build_text(id.to_string())],
        )?;
        if !exists.is_empty() {
            return Err(err(
                409,
                "version_conflict_engine_exception",
                format!("[{id}]: document already exists"),
            ));
        }
    }
    let (sql, params): (String, Vec<Value>) = if emb.is_some() {
        (
            format!(
                "INSERT INTO \"{table}\" (id, doc, emb) VALUES (?, ?, vector32(?)) 
                 ON CONFLICT(id) DO UPDATE SET doc = excluded.doc, emb = excluded.emb"
            ),
            vec![
                Value::build_text(id.to_string()),
                Value::build_text(doc_text),
                emb.expect("checked"),
            ],
        )
    } else if dense_field(mapping).is_some() {
        // vector_param already errored on missing field; unreachable
        // in practice, kept for type completeness.
        return Err(parsing("missing dense_vector value"));
    } else {
        (
            format!(
                "INSERT INTO \"{table}\" (id, doc, emb) VALUES (?, ?, NULL) 
                 ON CONFLICT(id) DO UPDATE SET doc = excluded.doc, emb = NULL"
            ),
            vec![
                Value::build_text(id.to_string()),
                Value::build_text(doc_text),
            ],
        )
    };
    exec_ok(conn, &sql, &params)
}

fn auto_id(seq: usize) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("auto-{nanos}-{seq}")
}

fn bulk(conn: &Arc<Connection>, index: &str, body: &[u8]) -> Resp {
    let mapping = match get_mapping(conn, index) {
        Ok(Some(m)) => m,
        Ok(None) => return not_found_index(index),
        Err(r) => return r,
    };
    let text = match std::str::from_utf8(body) {
        Ok(t) => t,
        Err(_) => return parsing("bulk body must be UTF-8 NDJSON"),
    };
    // Parse phase: validate everything before applying anything.
    enum Op {
        Put {
            id: String,
            doc: Json,
            create_only: bool,
        },
        Delete {
            id: String,
        },
    }
    let mut ops: Vec<Op> = Vec::new();
    let mut lines = text.lines().filter(|l| !l.trim().is_empty()).peekable();
    while lines.peek().is_some() {
        let action_line = lines.next().expect("peeked");
        let action: Json = match serde_json::from_str(action_line) {
            Ok(v) => v,
            Err(e) => {
                return err(
                    400,
                    "mapper_parsing_exception",
                    format!("invalid bulk action line: {e}"),
                )
            }
        };
        let Some(action_obj) = action.as_object().filter(|o| o.len() == 1) else {
            return parsing("bulk action line must be a single-key object");
        };
        let (kind, cfg) = action_obj.iter().next().expect("len 1");
        match kind.as_str() {
            "index" | "create" => {
                let source = lines.next();
                let Some(source) = source else {
                    return parsing("bulk: missing source line after action");
                };
                let doc: Json = match serde_json::from_str(source) {
                    Ok(v) => v,
                    Err(e) => {
                        return err(
                            400,
                            "mapper_parsing_exception",
                            format!("invalid bulk source line: {e}"),
                        )
                    }
                };
                if !doc.is_object() {
                    return parsing("bulk source must be a JSON object");
                }
                // Validate vector shape during parse phase too.
                if let Err(r) = vector_param(&doc, &mapping) {
                    return r;
                }
                let id = cfg
                    .get("_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| auto_id(ops.len()));
                ops.push(Op::Put {
                    id,
                    doc,
                    create_only: kind == "create",
                });
            }
            "delete" => {
                let Some(id) = cfg.get("_id").and_then(|v| v.as_str()) else {
                    return parsing("bulk delete requires _id");
                };
                ops.push(Op::Delete { id: id.to_string() });
            }
            other => return parsing(format!("unsupported bulk action [{other}]")),
        }
    }
    // Apply phase: one transaction (atomic bulk — documented deviation
    // from Elasticsearch per-item semantics in slice 1).
    if let Err(r) = exec_ok(conn, "BEGIN", &[]) {
        return r;
    }
    let table = table_name(index);
    for op in &ops {
        let res = match op {
            Op::Put {
                id,
                doc,
                create_only,
            } => put_doc(conn, index, &mapping, id, doc, *create_only),
            Op::Delete { id } => exec_ok(
                conn,
                &format!("DELETE FROM \"{table}\" WHERE id = ?"),
                &[Value::build_text(id.clone())],
            ),
        };
        if let Err(r) = res {
            let _ = exec_ok(conn, "ROLLBACK", &[]);
            return r;
        }
    }
    if let Err(r) = exec_ok(conn, "COMMIT", &[]) {
        let _ = exec_ok(conn, "ROLLBACK", &[]);
        return r;
    }
    (200, json!({"errors": false, "took": 0, "items": ops.len()}))
}

fn escape_tantivy_term(term: &str) -> String {
    let mut out = String::new();
    for ch in term.chars() {
        if "+-!(){}[]^\"~*?:\\".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn tantivy_from_match(spec: &Json) -> Result<String, Resp> {
    // spec: {"query": "...", "operator": "or"|"and"} or plain string in caller normalization
    let (text, and) = match spec {
        Json::String(s) => (s.clone(), false),
        Json::Object(o) => {
            let text = o
                .get("query")
                .and_then(|q| q.as_str())
                .ok_or_else(|| parsing("match requires a text [query]"))?
                .to_string();
            let op = o.get("operator").and_then(|v| v.as_str()).unwrap_or("or");
            match op {
                "or" => (text, false),
                "and" => (text, true),
                other => return Err(parsing(format!("unsupported match operator [{other}]"))),
            }
        }
        _ => return Err(parsing("match value must be text or an object")),
    };
    let terms: Vec<String> = text.split_whitespace().map(escape_tantivy_term).collect();
    if terms.is_empty() {
        return Ok(String::new());
    }
    Ok(terms.join(if and { " AND " } else { " " }))
}

struct Compiled {
    // SQL boolean fragments (without the leading WHERE), residual only.
    residual: Vec<String>,
    params: Vec<Value>,
    // Tantivy query string for fts_match/fts_score, if a match clause exists.
    fts_query: Option<String>,
}

fn compile_clause(clause: &Json, out: &mut Compiled, is_match: &mut bool) -> Result<(), Resp> {
    let Some(obj) = clause.as_object().filter(|o| o.len() == 1) else {
        return Err(parsing("query clause must be a single-key object"));
    };
    let (kind, spec) = obj.iter().next().expect("len 1");
    match kind.as_str() {
        "match" => {
            let Some(mo) = spec.as_object().filter(|o| o.len() == 1) else {
                return Err(parsing("[match] supports exactly one field in slice 1"));
            };
            let (field, mspec) = mo.iter().next().expect("len 1");
            if field.contains('.') {
                return Err(parsing(format!(
                    "nested [match] field [{field}] unsupported in slice 1"
                )));
            }
            if *is_match {
                return Err(parsing(
                    "at most one [match] clause is supported in slice 1",
                ));
            }
            *is_match = true;
            let q = tantivy_from_match(mspec)?;
            if !q.is_empty() {
                out.fts_query = Some(q);
            }
            Ok(())
        }
        "term" => {
            let Some(mo) = spec.as_object().filter(|o| o.len() == 1) else {
                return Err(parsing("[term] supports exactly one field"));
            };
            let (field, value) = mo.iter().next().expect("len 1");
            let path = json_path(field)?;
            out.residual
                .push(format!("json_extract(doc, '{path}') = ?"));
            out.params
                .push(json_to_core(value).map_err(|_| parsing("unsupported [term] value"))?);
            Ok(())
        }
        "range" => {
            let Some(mo) = spec.as_object().filter(|o| o.len() == 1) else {
                return Err(parsing("[range] supports exactly one field"));
            };
            let (field, bounds) = mo.iter().next().expect("len 1");
            let path = json_path(field)?;
            let Some(bounds) = bounds.as_object() else {
                return Err(parsing("[range] value must be an object"));
            };
            for (op, sqlop) in [("gte", ">="), ("lte", "<="), ("gt", ">"), ("lt", "<")] {
                if let Some(v) = bounds.get(op) {
                    out.residual
                        .push(format!("json_extract(doc, '{path}') {sqlop} ?"));
                    out.params
                        .push(json_to_core(v).map_err(|_| parsing("unsupported [range] value"))?);
                }
            }
            Ok(())
        }
        "exists" => Err(parsing("[exists] is not supported in slice 1")),
        other => Err(parsing(format!("unsupported query clause [{other}]"))),
    }
}

fn query_string_subset(q: &str) -> Result<String, Resp> {
    // Whitelist: terms, quoted phrases, AND/OR/NOT, parentheses are
    // rejected (parentheses change grouping semantics we do not map);
    // fuzzy/wildcard/regex/boost/field prefixes rejected explicitly.
    for bad in ['~', '*', '/', '^', '<', '>', '(', ')'] {
        if q.contains(bad) {
            return Err(parsing(format!(
                "query_string: unsupported character [{bad}] in slice 1"
            )));
        }
    }
    // Reject field: prefixes (word followed by ':') outside phrases.
    let mut in_phrase = false;
    let mut word = String::new();
    for ch in q.chars() {
        match ch {
            '"' => {
                in_phrase = !in_phrase;
                word.clear();
            }
            ':' if !in_phrase => {
                return Err(parsing(
                    "query_string: field prefixes are not supported in slice 1",
                ))
            }
            ' ' | '\t' => word.clear(),
            _ => {
                word.push(ch);
                let _ = &word;
            }
        }
    }
    if in_phrase {
        return Err(parsing("query_string: unterminated phrase"));
    }
    Ok(q.to_string())
}

fn compile_query(query: &Json) -> Result<Compiled, Resp> {
    let mut out = Compiled {
        residual: Vec::new(),
        params: Vec::new(),
        fts_query: None,
    };
    let mut has_match = false;
    let Some(obj) = query.as_object().filter(|o| o.len() == 1) else {
        return Err(parsing("query must be a single-key object"));
    };
    let (kind, spec) = obj.iter().next().expect("len 1");
    match kind.as_str() {
        "match_all" => Ok(out),
        "match" | "term" | "range" => {
            let wrapped = json!({kind: spec});
            compile_clause(&wrapped, &mut out, &mut has_match)?;
            Ok(out)
        }
        "query_string" => {
            let q = spec
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| parsing("[query_string] requires a [query] string"))?;
            out.fts_query = Some(query_string_subset(q)?);
            Ok(out)
        }
        "bool" => {
            let Some(bo) = spec.as_object() else {
                return Err(parsing("[bool] must be an object"));
            };
            if bo.contains_key("should") {
                return Err(parsing("[bool.should] is not supported in slice 1"));
            }
            if bo.contains_key("minimum_should_match") {
                return Err(parsing(
                    "[minimum_should_match] is not supported in slice 1",
                ));
            }
            for key in ["must", "filter"] {
                if let Some(clauses) = bo.get(key) {
                    let Some(arr) = clauses.as_array() else {
                        return Err(parsing(format!("[bool.{key}] must be an array")));
                    };
                    for clause in arr {
                        compile_clause(clause, &mut out, &mut has_match)?;
                    }
                }
            }
            if let Some(clauses) = bo.get("must_not") {
                let Some(arr) = clauses.as_array() else {
                    return Err(parsing("[bool.must_not] must be an array"));
                };
                for clause in arr {
                    // Only term/range (residual) clauses can be negated
                    // in slice 1; negating an FTS match would need a
                    // different pattern shape.
                    let mut sub = Compiled {
                        residual: Vec::new(),
                        params: Vec::new(),
                        fts_query: None,
                    };
                    let mut sub_match = false;
                    compile_clause(clause, &mut sub, &mut sub_match)?;
                    if sub.fts_query.is_some() {
                        return Err(parsing(
                            "[bool.must_not] with [match] is not supported in slice 1",
                        ));
                    }
                    for cond in sub.residual {
                        out.residual.push(format!("NOT ({cond})"));
                    }
                    out.params.extend(sub.params);
                }
            }
            Ok(out)
        }
        other => Err(parsing(format!("unsupported query clause [{other}]"))),
    }
}

struct SearchPage {
    total: i64,
    hits: Vec<Json>,
    aggregations: Option<Map<String, Json>>,
}

enum AggSpec {
    Terms {
        field: String,
        size: i64,
        missing: Option<Json>,
        min_doc_count: i64,
        order_count_desc: bool,
        order_key_desc: bool,
        key_primary: bool,
    },
    Metric {
        func: &'static str,
        field: String,
        missing: Option<Json>,
    },
}

fn sql_literal(v: &Json) -> Result<String, Resp> {
    Ok(match v {
        Json::Null => "NULL".to_string(),
        Json::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        Json::Number(n) => n.to_string(),
        Json::String(s) => format!("'{}'", s.replace('\'', "''")),
        _ => return Err(parsing("unsupported [missing] value")),
    })
}

fn parse_aggs(body: &Json) -> Result<Vec<(String, AggSpec)>, Resp> {
    let Some(node) = body.get("aggs").or_else(|| body.get("aggregations")) else {
        return Ok(Vec::new());
    };
    let Some(obj) = node.as_object() else {
        return Err(parsing("[aggs] must be an object"));
    };
    let mut out = Vec::new();
    for (name, spec) in obj {
        let Some(spec_obj) = spec.as_object() else {
            return Err(parsing(format!("aggregation [{name}] must be an object")));
        };
        if spec_obj.contains_key("aggs") || spec_obj.contains_key("aggregations") {
            return Err(parsing(format!(
                "nested aggregations inside [{name}] are not supported in slice 1"
            )));
        }
        let kinds: Vec<&String> = spec_obj.keys().collect();
        if kinds.len() != 1 {
            return Err(parsing(format!(
                "aggregation [{name}] must contain exactly one aggregation type"
            )));
        }
        let kind = kinds[0].as_str();
        let cfg = &spec_obj[kind];
        let field = cfg
            .get("field")
            .and_then(|v| v.as_str())
            .ok_or_else(|| parsing(format!("aggregation [{name}] requires a [field]")))?
            .to_string();
        let _ = json_path(&field)?;
        if kind != "terms" {
            for opt in cfg
                .as_object()
                .expect("cfg object checked by caller")
                .keys()
            {
                if !matches!(opt.as_str(), "field" | "missing") {
                    return Err(parsing(format!(
                        "aggregation [{name}]: unsupported option [{opt}] in slice 1"
                    )));
                }
            }
        }
        let missing = cfg.get("missing").cloned();
        let spec_parsed = match kind {
            "terms" => {
                for opt in cfg
                    .as_object()
                    .expect("cfg object checked by caller")
                    .keys()
                {
                    if !matches!(
                        opt.as_str(),
                        "field" | "size" | "order" | "missing" | "min_doc_count"
                    ) {
                        return Err(parsing(format!(
                            "terms agg [{name}]: unsupported option [{opt}] in slice 1"
                        )));
                    }
                }
                let opt_i64 = |key: &str| -> Result<Option<i64>, Resp> {
                    match cfg.get(key) {
                        None => Ok(None),
                        Some(v) => v
                            .as_i64()
                            .ok_or_else(|| {
                                parsing(format!("terms agg [{name}]: [{key}] must be an integer"))
                            })
                            .map(Some),
                    }
                };
                let size = opt_i64("size")?.unwrap_or(10);
                if !(0..=MAX_WINDOW).contains(&size) {
                    return Err(err(
                        400,
                        "illegal_argument_exception",
                        format!("terms agg [{name}]: [size] must be between 0 and {MAX_WINDOW}"),
                    ));
                }
                let min_doc_count = opt_i64("min_doc_count")?.unwrap_or(0);
                if min_doc_count < 0 {
                    return Err(parsing(format!(
                        "terms agg [{name}]: [min_doc_count] must be non-negative"
                    )));
                }
                // Order: {_count|_key: asc|desc} as object or 1-entry
                // array. The named criterion is primary (ES semantics);
                // _count ties break by key asc.
                let (order_count_desc, order_key_desc, key_primary) = match cfg.get("order") {
                    None => (true, false, false),
                    Some(order_v) => {
                        let entry: &Map<String, Json> = match order_v {
                            Json::Object(o) => o,
                            Json::Array(a) if a.len() == 1 => {
                                a[0].as_object().ok_or_else(|| {
                                    parsing(format!("terms agg [{name}]: invalid [order]"))
                                })?
                            }
                            _ => {
                                return Err(parsing(format!(
                                    "terms agg [{name}]: [order] must be an object or 1-entry array"
                                )))
                            }
                        };
                        if entry.len() != 1 {
                            return Err(parsing(format!(
                                "terms agg [{name}]: [order] must have one entry in slice 1"
                            )));
                        }
                        let (k, dir) = entry.iter().next().expect("len 1");
                        let desc = match dir.as_str() {
                            Some("desc") => true,
                            Some("asc") => false,
                            _ => {
                                return Err(parsing(format!(
                                "terms agg [{name}]: [order] direction must be \"asc\" or \"desc\""
                            )))
                            }
                        };
                        match k.as_str() {
                            "_count" => (desc, false, false),
                            "_key" => (false, desc, true),
                            other => {
                                return Err(parsing(format!(
                                    "terms agg [{name}]: unsupported order key [{other}]"
                                )))
                            }
                        }
                    }
                };
                AggSpec::Terms {
                    field,
                    size,
                    missing,
                    min_doc_count,
                    order_count_desc,
                    order_key_desc,
                    key_primary,
                }
            }
            "avg" => AggSpec::Metric {
                func: "avg",
                field,
                missing,
            },
            "sum" => AggSpec::Metric {
                func: "sum",
                field,
                missing,
            },
            "min" => AggSpec::Metric {
                func: "min",
                field,
                missing,
            },
            "max" => AggSpec::Metric {
                func: "max",
                field,
                missing,
            },
            "value_count" => AggSpec::Metric {
                func: "count",
                field,
                missing,
            },
            other => {
                return Err(parsing(format!(
                    "unsupported aggregation type [{other}] in [{name}]"
                )))
            }
        };
        out.push((name.clone(), spec_parsed));
    }
    Ok(out)
}

fn core_value_to_key_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Numeric(turso_core::Numeric::Integer(i)) => json!(*i),
        Value::Numeric(turso_core::Numeric::Float(f)) => json!(f64::from(*f)),
        Value::Text(t) => Json::String(t.as_str().to_string()),
        Value::Blob(b) => Json::String(hex_string(b)),
    }
}

fn hex_string(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn run_aggs(
    conn: &Arc<Connection>,
    table: &str,
    count_where: &str,
    where_params: &[Value],
    specs: &[(String, AggSpec)],
) -> Result<Map<String, Json>, Resp> {
    let mut out = Map::new();
    for (name, spec) in specs {
        let result = match spec {
            AggSpec::Terms {
                field,
                size,
                missing,
                min_doc_count,
                order_count_desc,
                order_key_desc,
                key_primary,
            } => {
                let path = json_path(field)?;
                let extract = format!("json_extract(doc, '{path}')");
                let (key_expr, extra_cond) = match missing {
                    Some(m) => (format!("COALESCE({extract}, {})", sql_literal(m)?), None),
                    None => (extract.clone(), Some(format!("{extract} IS NOT NULL"))),
                };
                let agg_where = match (&extra_cond, count_where.is_empty()) {
                    (None, _) => count_where.to_string(),
                    (Some(cond), true) => format!(" WHERE {cond}"),
                    (Some(cond), false) => format!("{count_where} AND {cond}"),
                };
                let total_sql = format!("SELECT count(*) FROM \"{table}\"{agg_where}");
                let total_rows = exec(conn, &total_sql, where_params)
                    .map_err(|_| internal("aggregation execution failed"))?;
                let agg_total: i64 = match total_rows.first().map(|r| &r[0]) {
                    Some(Value::Numeric(turso_core::Numeric::Integer(i))) => *i,
                    _ => 0,
                };
                let order = if *key_primary {
                    format!("k {}", if *order_key_desc { "DESC" } else { "ASC" })
                } else {
                    format!(
                        "c {}, k ASC",
                        if *order_count_desc { "DESC" } else { "ASC" }
                    )
                };
                let sql = format!(
                    "SELECT {key_expr} AS k, count(*) AS c FROM \"{table}\"{agg_where} 
                     GROUP BY k HAVING c >= ? ORDER BY {order} LIMIT ?"
                );
                let mut params = where_params.to_vec();
                params.push(Value::from_i64(*min_doc_count));
                params.push(Value::from_i64(*size));
                let rows = exec(conn, &sql, &params)
                    .map_err(|_| internal("aggregation execution failed"))?;
                let mut buckets = Vec::new();
                let mut returned: i64 = 0;
                for row in &rows {
                    let c = match &row[1] {
                        Value::Numeric(turso_core::Numeric::Integer(i)) => *i,
                        _ => 0,
                    };
                    returned += c;
                    buckets.push(json!({"key": core_value_to_key_json(&row[0]), "doc_count": c}));
                }
                json!({
                    "doc_count_error_upper_bound": 0,
                    "sum_other_doc_count": (agg_total - returned).max(0),
                    "buckets": buckets,
                })
            }
            AggSpec::Metric {
                func,
                field,
                missing,
            } => {
                let path = json_path(field)?;
                let extract = format!("json_extract(doc, '{path}')");
                let arg = if *func == "count" {
                    match missing {
                        Some(m) => format!("COALESCE({extract}, {})", sql_literal(m)?),
                        None => extract.clone(),
                    }
                } else {
                    match missing {
                        Some(m) => format!(
                            "CASE WHEN {extract} IS NULL THEN {}                              WHEN typeof({extract}) IN ('integer','real') THEN {extract} END",
                            sql_literal(m)?
                        ),
                        None => format!(
                            "CASE WHEN typeof({extract}) IN ('integer','real') THEN {extract} END"
                        ),
                    }
                };
                let func_expr = if *func == "sum" {
                    format!("COALESCE(sum({arg}), 0)")
                } else {
                    format!("{func}({arg})")
                };
                let sql = format!("SELECT {func_expr} FROM \"{table}\"{count_where}");
                let rows = exec(conn, &sql, where_params)
                    .map_err(|_| internal("aggregation execution failed"))?;
                let v = rows
                    .first()
                    .map(|r| core_value_to_key_json(&r[0]))
                    .unwrap_or(Json::Null);
                json!({"value": v})
            }
        };
        out.insert(name.clone(), result);
    }
    Ok(out)
}

fn run_search(conn: &Arc<Connection>, index: &str, body: &Json) -> Result<SearchPage, Resp> {
    let mapping = match get_mapping(conn, index)? {
        Some(m) => m,
        None => return Err(not_found_index(index)),
    };
    let table = table_name(index);
    let agg_specs = parse_aggs(body)?;
    for clause in [
        "highlight",
        "_source",
        "post_filter",
        "suggest",
        "script_fields",
    ] {
        if body.get(clause).is_some() {
            return Err(parsing(format!("[{clause}] is not supported in slice 1")));
        }
    }
    let from = body.get("from").and_then(|v| v.as_i64()).unwrap_or(0);
    let size = body.get("size").and_then(|v| v.as_i64()).unwrap_or(10);
    if from < 0 || size < 0 {
        return Err(parsing("[from]/[size] must be non-negative"));
    }
    match from.checked_add(size) {
        Some(sum) if sum <= MAX_WINDOW => {}
        _ => {
            return Err(parsing(format!(
                "result window too large: from+size must be <= {MAX_WINDOW}"
            )))
        }
    }

    let dense = dense_field(&mapping);
    let knn = body.get("knn");
    if knn.is_some() && dense.is_none() {
        return Err(parsing("[knn] requires a dense_vector mapping field"));
    }

    // Sort specification: single field or _score (default by query kind).
    let mut sort_field: Option<(String, bool)> = None; // (json path or "_score", desc)
    if let Some(sort) = body.get("sort") {
        let arr = sort
            .as_array()
            .ok_or_else(|| parsing("[sort] must be an array"))?;
        if arr.len() > 1 {
            return Err(parsing(
                "only a single [sort] field is supported in slice 1",
            ));
        }
        if let Some(first) = arr.first() {
            match first {
                Json::String(s) => {
                    let (f, desc) = s
                        .strip_suffix(":desc")
                        .map(|f| (f, true))
                        .or_else(|| s.strip_suffix(":asc").map(|f| (f, false)))
                        .unwrap_or((s.as_str(), false));
                    sort_field = Some((f.to_string(), desc));
                }
                Json::Object(o) => {
                    let Some((f, spec)) = o.iter().next() else {
                        return Err(parsing("empty [sort] object"));
                    };
                    let desc = spec
                        .get("order")
                        .and_then(|v| v.as_str())
                        .map(|o| o == "desc")
                        .unwrap_or(false);
                    sort_field = Some((f.clone(), desc));
                }
                _ => return Err(parsing("unsupported [sort] entry")),
            }
        }
    }

    if let Some(knn) = knn {
        let hybrid_query = body
            .get("query")
            .filter(|q| !q.as_object().is_some_and(|o| o.contains_key("match_all")));
        if body.get("sort").is_some() {
            return Err(parsing(
                "[knn] combined with [sort] is not supported in slice 1",
            ));
        }
        if !agg_specs.is_empty() {
            return Err(parsing(
                "[knn] combined with [aggs] is not supported in slice 1",
            ));
        }
        return match hybrid_query {
            Some(q) => run_hybrid(conn, index, &table, knn, q, from, size),
            None => run_knn(conn, index, &table, knn, from, size),
        };
    }

    let query_json = body
        .get("query")
        .cloned()
        .unwrap_or_else(|| json!({"match_all": {}}));
    let compiled = compile_query(&query_json)?;
    let has_match = compiled.fts_query.is_some();
    if !has_match && sort_field.as_ref().is_some_and(|(f, _)| f == "_score") {
        return Err(parsing(
            "sorting by [_score] requires a [match] or [query_string] query",
        ));
    }
    if has_match && sort_field.as_ref().is_some_and(|(f, _)| f != "_score") {
        return Err(parsing(
            "sorting by a document field together with a [match] query is not supported in slice 1",
        ));
    }

    // Total + page run inside one read transaction so both read the
    // same snapshot. (A COUNT(*) OVER() window in the page query
    // breaks FTS pattern matching, so the count is a separate
    // statement in the same transaction.) Parameter order follows
    // placeholder appearance in each SQL text.
    // Page-query shape notes (learned from planner pattern rules):
    // - fts_score/fts_match arguments must be *identical expressions*
    //   (the same literal), so the Tantivy string is inlined as a SQL
    //   literal (single quotes doubled) instead of two distinct `?`.
    // - OFFSET rejects the composite TopK pattern, so match queries
    //   are restricted to from=0 in slice 1 (explicit error).
    // - The indexed `doc` column is not selected on the match path
    //   (pattern result shape); _source is fetched per hit inside
    //   the same read transaction.
    if has_match && from > 0 {
        return Err(parsing(
            "deep pagination with a [match] query is not supported in slice 1 (from must be 0)",
        ));
    }
    let lit = |q: &str| q.replace('\'', "''");
    let mut count_parts: Vec<String> = Vec::new();
    if has_match {
        count_parts.push(format!(
            "fts_match(doc, '{}')",
            lit(compiled.fts_query.as_ref().expect("checked"))
        ));
    }
    count_parts.extend(compiled.residual.iter().cloned());
    let count_where = if count_parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", count_parts.join(" AND "))
    };
    let order_sql = match &sort_field {
        Some((f, desc)) if f == "_score" => {
            format!(
                " ORDER BY score {}, id ASC",
                if *desc { "DESC" } else { "ASC" }
            )
        }
        Some((f, desc)) => {
            let path = json_path(f)?;
            format!(
                " ORDER BY json_extract(doc, '{path}') {}, id ASC",
                if *desc { "DESC" } else { "ASC" }
            )
        }
        None => {
            if has_match {
                " ORDER BY score DESC, id ASC".to_string()
            } else {
                " ORDER BY id ASC".to_string()
            }
        }
    };
    exec_ok(conn, "BEGIN", &[])?;
    let count_rows = exec(
        conn,
        &format!("SELECT count(*) FROM \"{table}\"{count_where}"),
        &compiled.params,
    )
    .map_err(|_| internal("search execution failed"));
    let total = match count_rows {
        Ok(rows) => match rows.first().map(|r| &r[0]) {
            Some(Value::Numeric(turso_core::Numeric::Integer(i))) => *i,
            _ => 0,
        },
        Err(e) => {
            let _ = exec_ok(conn, "ROLLBACK", &[]);
            return Err(e);
        }
    };
    let fetch_doc_per_hit = has_match;
    let select_cols = if has_match {
        format!(
            "id, fts_score(doc, '{}') AS score",
            lit(compiled.fts_query.as_ref().expect("checked"))
        )
    } else {
        "id, doc".to_string()
    };
    let mut page_sql =
        format!("SELECT {select_cols} FROM \"{table}\"{count_where}{order_sql} LIMIT ?");
    if from > 0 {
        page_sql.push_str(" OFFSET ?");
    }
    let mut page_params: Vec<Value> = compiled.params.clone();
    page_params.push(Value::from_i64(size));
    if from > 0 {
        page_params.push(Value::from_i64(from));
    }
    let page_rows = exec(conn, &page_sql, &page_params);
    let mut fetched_docs: Vec<String> = Vec::new();
    if let Ok(rows) = &page_rows {
        if fetch_doc_per_hit {
            for row in rows {
                let id = match &row[0] {
                    Value::Text(t) => t.as_str().to_string(),
                    _ => continue,
                };
                match exec(
                    conn,
                    &format!("SELECT doc FROM \"{table}\" WHERE id = ?"),
                    &[Value::build_text(id)],
                ) {
                    Ok(docs) => fetched_docs.push(match docs.first().map(|r| &r[0]) {
                        Some(Value::Text(t)) => t.as_str().to_string(),
                        _ => String::new(),
                    }),
                    Err(_) => fetched_docs.push(String::new()),
                }
            }
        }
    }
    let aggs_requested = body.get("aggs").is_some() || body.get("aggregations").is_some();
    let aggregations = if agg_specs.is_empty() && !aggs_requested {
        None
    } else {
        match run_aggs(conn, &table, &count_where, &compiled.params, &agg_specs) {
            Ok(map) => Some(map),
            Err(e) => {
                let _ = exec_ok(conn, "ROLLBACK", &[]);
                return Err(e);
            }
        }
    };
    let _ = exec_ok(conn, "COMMIT", &[]);
    let rows = page_rows.map_err(|_| internal("search execution failed"))?;
    let mut hits = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let id = match &row[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => continue,
        };
        let doc_text = if fetch_doc_per_hit {
            fetched_docs.get(idx).cloned().unwrap_or_default()
        } else {
            match &row[1] {
                Value::Text(t) => t.as_str().to_string(),
                _ => continue,
            }
        };
        if doc_text.is_empty() && fetch_doc_per_hit {
            continue;
        }
        let score = if has_match {
            match &row[1] {
                Value::Numeric(turso_core::Numeric::Float(f)) => f64::from(*f),
                Value::Numeric(turso_core::Numeric::Integer(i)) => *i as f64,
                _ => 0.0,
            }
        } else {
            1.0
        };
        let source: Json = serde_json::from_str(&doc_text).unwrap_or(Json::Null);
        hits.push(json!({"_index": index, "_id": id, "_score": score, "_source": source}));
    }
    Ok(SearchPage {
        total,
        hits,
        aggregations,
    })
}

fn parse_knn(
    conn: &Arc<Connection>,
    index: &str,
    knn: &Json,
) -> Result<(String, i64, Vec<Json>), Resp> {
    let Some(obj) = knn.as_object() else {
        return Err(parsing("[knn] must be an object"));
    };
    if obj.contains_key("num_candidates") {
        return Err(parsing(
            "[knn.num_candidates] (approximate search) is not supported in slice 1; 
             this frontend never silently approximates",
        ));
    }
    let qv = obj
        .get("query_vector")
        .and_then(|v| v.as_array())
        .ok_or_else(|| parsing("[knn.query_vector] must be an array of numbers"))?;
    if qv.iter().any(|v| !v.is_number()) {
        return Err(parsing("[knn.query_vector] must be an array of numbers"));
    }
    let expected_field = dense_field(&get_mapping(conn, index)?.expect("mapping exists for knn"));
    if let Some(f) = obj.get("field").and_then(|v| v.as_str()) {
        if Some(f.to_string()) != expected_field {
            return Err(parsing(format!(
                "[knn.field] [{f}] does not match the dense_vector field"
            )));
        }
    }
    let k = obj.get("k").and_then(|v| v.as_i64()).unwrap_or(10);
    Ok((Json::Array(qv.clone()).to_string(), k, qv.clone()))
}

/// Hybrid `query` + `knn` via one SQL RRF statement (T12 recipe shape):
/// both branches keep their exact pattern shapes inside subqueries,
/// the outer query fuses ranks with SUM(1.0/(60+rank)). With bound
/// parameters the planner may fall back to scan+sort for a branch;
/// results stay exact either way (approx dense indexes disclose via
/// EQP at the SQL level, documented in the manual).
fn run_hybrid(
    conn: &Arc<Connection>,
    index: &str,
    table: &str,
    knn: &Json,
    query_json: &Json,
    from: i64,
    size: i64,
) -> Result<SearchPage, Resp> {
    let (qv_json, k, _qv) = parse_knn(conn, index, knn)?;
    if k < 0 {
        return Err(parsing("[knn.k] must be non-negative"));
    }
    let compiled = compile_query(query_json)?;
    let Some(fts_q) = compiled.fts_query.clone() else {
        return Err(parsing(
            "hybrid [query]+[knn] requires a [match] or [query_string] query in slice 1",
        ));
    };
    if k == 0 {
        // Explicit k=0: honoured as an empty candidate set, matching
        // the knn-only path (total 0), never widened.
        return Ok(SearchPage {
            total: 0,
            hits: Vec::new(),
            aggregations: None,
        });
    }
    let branch_k = k.max(from + size).min(MAX_WINDOW);
    let lit = fts_q.replace('\'', "''");
    let residual_sql = if compiled.residual.is_empty() {
        String::new()
    } else {
        format!(" AND {}", compiled.residual.join(" AND "))
    };
    let branches = format!(
        "SELECT id, ROW_NUMBER() OVER (ORDER BY score DESC, id ASC) AS rank FROM (\
         SELECT id, fts_score(doc, '{lit}') AS score FROM \"{table}\" \
         WHERE fts_match(doc, '{lit}'){residual_sql} ORDER BY score DESC, id ASC LIMIT ?)\
       UNION ALL \
       SELECT id, ROW_NUMBER() OVER (ORDER BY d ASC, id ASC) AS rank FROM (\
         SELECT id, vector_distance_cos(emb, vector32(?)) AS d FROM \"{table}\" \
         ORDER BY d ASC LIMIT ?)"
    );
    let sql = format!(
        "WITH fused AS (SELECT id, SUM(1.0/(60+rank)) AS rrf FROM ({branches}) GROUP BY id) \
         SELECT f.id, d.doc, f.rrf, COUNT(*) OVER() AS __total \
         FROM fused f JOIN \"{table}\" d ON d.id = f.id \
         ORDER BY f.rrf DESC, f.id ASC LIMIT ? OFFSET ?"
    );
    let mut params: Vec<Value> = compiled.params.clone();
    params.push(Value::from_i64(branch_k));
    params.push(Value::build_text(qv_json.clone()));
    params.push(Value::from_i64(branch_k));
    params.push(Value::from_i64(size));
    params.push(Value::from_i64(from));
    let rows = exec(conn, &sql, &params).map_err(|_| internal("hybrid search execution failed"))?;
    if rows.is_empty() {
        // Empty page can mean "beyond the fused end" (from >= total
        // or size=0), not "no candidates": recount the fused union
        // (same branches/params, no outer LIMIT) like run_knn does.
        let count_sql = format!(
            "WITH fused AS (SELECT id, SUM(1.0/(60+rank)) AS rrf FROM ({branches}) GROUP BY id) \
             SELECT count(*) FROM fused"
        );
        let mut count_params: Vec<Value> = compiled.params.clone();
        count_params.push(Value::from_i64(branch_k));
        count_params.push(Value::build_text(qv_json));
        count_params.push(Value::from_i64(branch_k));
        let count_rows = exec(conn, &count_sql, &count_params)
            .map_err(|_| internal("hybrid search execution failed"))?;
        let total = match count_rows.first().map(|r| &r[0]) {
            Some(Value::Numeric(turso_core::Numeric::Integer(i))) => *i,
            _ => 0,
        };
        return Ok(SearchPage {
            total,
            hits: Vec::new(),
            aggregations: None,
        });
    }
    let total = match &rows[0][3] {
        Value::Numeric(turso_core::Numeric::Integer(i)) => *i,
        _ => rows.len() as i64,
    };
    let mut hits = Vec::new();
    for row in &rows {
        let id = match &row[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => continue,
        };
        let doc_text = match &row[1] {
            Value::Text(t) => t.as_str().to_string(),
            _ => continue,
        };
        let rrf = match &row[2] {
            Value::Numeric(turso_core::Numeric::Float(f)) => f64::from(*f),
            Value::Numeric(turso_core::Numeric::Integer(i)) => *i as f64,
            _ => 0.0,
        };
        let source: Json = serde_json::from_str(&doc_text).unwrap_or(Json::Null);
        hits.push(json!({"_index": index, "_id": id, "_score": rrf, "_source": source}));
    }
    Ok(SearchPage {
        total,
        hits,
        aggregations: None,
    })
}

fn run_knn(
    conn: &Arc<Connection>,
    index: &str,
    table: &str,
    knn: &Json,
    from: i64,
    size: i64,
) -> Result<SearchPage, Resp> {
    let (qv_json, k, _qv) = parse_knn(conn, index, knn)?;
    if k < 0 {
        return Err(parsing("[knn.k] must be non-negative"));
    }
    // Exact dense pattern: no extra WHERE (all rows carry emb when a
    // dense_vector field is mapped; inserts enforce it).
    let sql = format!(
        "SELECT id, doc, vector_distance_cos(emb, vector32(?)) AS __dist, 
         COUNT(*) OVER() AS __total FROM \"{table}\" 
         ORDER BY __dist ASC, id ASC LIMIT ? OFFSET ?"
    );
    // LIMIT fetches at most from+size of the k candidates; OFFSET pages.
    let params = vec![
        Value::build_text(qv_json),
        Value::from_i64(k.min(from + size)),
        Value::from_i64(from),
    ];
    let rows = exec(conn, &sql, &params).map_err(|_| internal("knn execution failed"))?;
    if rows.is_empty() {
        // Page beyond the candidate count: total is still
        // min(k, table rows), not zero (the window total is
        // unavailable on an empty page).
        let count_rows = exec(conn, &format!("SELECT count(*) FROM \"{table}\""), &[])?;
        let n = match count_rows.first().map(|r| &r[0]) {
            Some(Value::Numeric(turso_core::Numeric::Integer(i))) => *i,
            _ => 0,
        };
        return Ok(SearchPage {
            total: n.min(k),
            hits: Vec::new(),
            aggregations: None,
        });
    }
    let total = match &rows[0][3] {
        Value::Numeric(turso_core::Numeric::Integer(i)) => *i,
        _ => rows.len() as i64,
    };
    let mut hits = Vec::new();
    for row in &rows {
        let id = match &row[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => continue,
        };
        let doc_text = match &row[1] {
            Value::Text(t) => t.as_str().to_string(),
            _ => continue,
        };
        let dist = match &row[2] {
            Value::Numeric(turso_core::Numeric::Float(f)) => f64::from(*f),
            Value::Numeric(turso_core::Numeric::Integer(i)) => *i as f64,
            _ => 0.0,
        };
        let source: Json = serde_json::from_str(&doc_text).unwrap_or(Json::Null);
        // ES knn _score is a similarity; map distance d to 1/(1+d).
        hits.push(json!({"_index": index, "_id": id, "_score": 1.0/(1.0+dist), "_source": source}));
    }
    Ok(SearchPage {
        total: total.min(k),
        hits,
        aggregations: None,
    })
}

/// Handle one HTTP request. `token_ok` is the caller's auth verdict.
pub fn handle(
    conn: &Arc<Connection>,
    method: &str,
    path: &str,
    body: &[u8],
    token_ok: bool,
) -> Resp {
    if !token_ok {
        return err(401, "security_exception", "missing or invalid bearer token");
    }
    let path_clean = path.split('?').next().unwrap_or("/");
    let segments: Vec<&str> = path_clean.split('/').filter(|s| !s.is_empty()).collect();
    match (method, segments.as_slice()) {
        ("GET", []) => err(404, "not_found", "root document is not served in slice 1"),
        ("PUT", [index]) => {
            let body_json: Json = if body.is_empty() {
                json!({"mappings": {"properties": {}}})
            } else {
                match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return parsing(format!("invalid JSON body: {e}")),
                }
            };
            match validate_mapping(&body_json) {
                Ok(mapping) => create_index(conn, index, &mapping),
                Err(r) => r,
            }
        }
        ("PUT", [index, "_mapping"]) | ("POST", [index, "_mapping"]) => {
            // Mapping update before any documents exist.
            let body_json: Json = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => return parsing(format!("invalid JSON body: {e}")),
            };
            let mapping = match validate_mapping(&body_json) {
                Ok(m) => m,
                Err(r) => return r,
            };
            match get_mapping(conn, index) {
                Ok(None) => create_index(conn, index, &mapping),
                Ok(Some(_existing)) => {
                    let table = table_name(index);
                    match doc_count(conn, &table) {
                        Ok(0) => {
                            let mapping_json = Json::Object(mapping).to_string();
                            match exec_ok(
                                conn,
                                "UPDATE _es_meta SET mapping = ? WHERE name = ?",
                                &[
                                    Value::build_text(mapping_json),
                                    Value::build_text(index.to_string()),
                                ],
                            ) {
                                Ok(()) => (200, json!({"acknowledged": true, "index": index})),
                                Err(r) => r,
                            }
                        }
                        Ok(_) => err(
                            400,
                            "illegal_argument_exception",
                            "mapping updates after documents exist are not supported in slice 1",
                        ),
                        Err(r) => r,
                    }
                }
                Err(r) => r,
            }
        }
        ("GET", [index, "_mapping"]) => match get_mapping(conn, index) {
            Ok(Some(m)) => (200, json!({index.to_string(): {"mappings": m}})),
            Ok(None) => not_found_index(index),
            Err(r) => r,
        },
        ("PUT", [index, "_doc", id]) | ("POST", [index, "_doc", id]) => {
            let mapping = match get_mapping(conn, index) {
                Ok(Some(m)) => m,
                Ok(None) => return not_found_index(index),
                Err(r) => return r,
            };
            let doc: Json = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => {
                    return err(
                        400,
                        "mapper_parsing_exception",
                        format!("invalid document JSON: {e}"),
                    )
                }
            };
            match put_doc(conn, index, &mapping, id, &doc, false) {
                Ok(()) => (
                    200,
                    json!({"_index": index, "_id": id, "result": "created"}),
                ),
                Err(r) => r,
            }
        }
        ("GET", [index, "_doc", id]) => {
            match get_mapping(conn, index) {
                Ok(Some(_)) => {}
                Ok(None) => return not_found_index(index),
                Err(r) => return r,
            }
            let table = table_name(index);
            match exec(
                conn,
                &format!("SELECT doc FROM \"{table}\" WHERE id = ?"),
                &[Value::build_text(id.to_string())],
            ) {
                Ok(rows) => match rows.first() {
                    Some(row) => {
                        let doc: Json = match &row[0] {
                            Value::Text(t) => {
                                serde_json::from_str(t.as_str()).unwrap_or(Json::Null)
                            }
                            _ => Json::Null,
                        };
                        (
                            200,
                            json!({"_index": index, "_id": id, "found": true, "_source": doc}),
                        )
                    }
                    None => err(
                        404,
                        "document_missing_exception",
                        format!("[{id}]: document missing"),
                    ),
                },
                Err(r) => r,
            }
        }
        ("DELETE", [index, "_doc", id]) => {
            match get_mapping(conn, index) {
                Ok(Some(_)) => {}
                Ok(None) => return not_found_index(index),
                Err(r) => return r,
            }
            let table = table_name(index);
            match exec_ok(
                conn,
                &format!("DELETE FROM \"{table}\" WHERE id = ?"),
                &[Value::build_text(id.to_string())],
            ) {
                Ok(()) => (
                    200,
                    json!({"_index": index, "_id": id, "result": "deleted"}),
                ),
                Err(r) => r,
            }
        }
        ("POST", [index, "_bulk"]) | ("PUT", [index, "_bulk"]) => bulk(conn, index, body),
        ("POST", [index, "_search"]) | ("GET", [index, "_search"]) => {
            let body_json: Json = if body.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return parsing(format!("invalid JSON body: {e}")),
                }
            };
            match run_search(conn, index, &body_json) {
                Ok(page) => {
                    let max_score = page
                        .hits
                        .iter()
                        .filter_map(|h| h.get("_score").and_then(|s| s.as_f64()))
                        .fold(f64::NEG_INFINITY, f64::max);
                    let max_score = if max_score.is_finite() {
                        max_score
                    } else {
                        0.0
                    };
                    let mut resp = json!({
                        "took": 0,
                        "timed_out": false,
                        "_shards": {"total": 1, "successful": 1, "skipped": 0, "failed": 0},
                        "hits": {
                            "total": {"value": page.total, "relation": "eq"},
                            "max_score": max_score,
                            "hits": page.hits,
                        }
                    });
                    if let Some(aggs) = page.aggregations {
                        resp["aggregations"] = Json::Object(aggs);
                    }
                    (200, resp)
                }
                Err((404, _)) => not_found_index(index),
                Err(r) => r,
            }
        }
        _ => err(
            404,
            "not_found",
            format!("no route for {method} {path_clean} in slice 1"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use turso_core::io::PlatformIO;
    use turso_core::{ConnectOpts, Database, DatabaseOpts, OpenFlags, SessionRole};
    use turso_sqlite::SqliteDialect;

    fn test_conn() -> (tempfile::TempDir, Arc<Connection>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("es-test.db");
        #[allow(clippy::arc_with_non_send_sync)]
        let io = Arc::new(PlatformIO::new().unwrap());
        let opts = DatabaseOpts::new().with_index_method(true);
        let db = Database::open_file_with_flags(
            io,
            path.to_str().unwrap(),
            OpenFlags::default(),
            opts,
            None,
            Arc::new(SqliteDialect),
        )
        .unwrap();
        let conn = db
            .connect(ConnectOpts::new(SessionRole::Superuser))
            .unwrap();
        (dir, conn)
    }

    #[test]
    fn valid_index_name_rules() {
        assert!(valid_index_name("docs"));
        assert!(valid_index_name("my-index_1.2"));
        assert!(!valid_index_name("Docs"));
        assert!(!valid_index_name("../x"));
        assert!(!valid_index_name("sqlite_master"));
        assert!(!valid_index_name(""));
    }

    #[test]
    fn unauthenticated_is_401() {
        let (_dir, conn) = test_conn();
        let (status, body) = handle(&conn, "PUT", "/docs", b"{}", false);
        assert_eq!(status, 401);
        assert_eq!(body["error"]["type"], "security_exception");
    }

    #[test]
    fn create_index_and_bulk_match_oracle() {
        let (_dir, conn) = test_conn();
        let mapping =
            br#"{"mappings":{"properties":{"title":{"type":"text"},"n":{"type":"long"}}}}"#;
        let (status, _) = handle(&conn, "PUT", "/docs", mapping, true);
        assert_eq!(status, 200);
        let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"turso database engine\",\"n\":1}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"turso turso turso\",\"n\":2}\n{\"index\":{\"_id\":\"3\"}}\n{\"title\":\"unrelated words\",\"n\":3}\n";
        let (status, body) = handle(&conn, "POST", "/docs/_bulk", bulk, true);
        assert_eq!(status, 200, "{body}");
        let search = br#"{"query":{"match":{"title":"turso"}},"size":10}"#;
        let (status, resp) = handle(&conn, "POST", "/docs/_search", search, true);
        assert_eq!(status, 200, "{resp}");
        assert_eq!(resp["hits"]["total"]["value"], 2);
        let ids: Vec<&str> = resp["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["2", "1"], "stronger title match must rank first");
    }

    #[test]
    fn truncated_bulk_is_atomic() {
        let (_dir, conn) = test_conn();
        let mapping = br#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#;
        assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
        // Second source line is malformed JSON: nothing may be indexed.
        let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"ok\"}\n{\"index\":{\"_id\":\"2\"}}\n{bad json}\n";
        let (status, _) = handle(&conn, "POST", "/docs/_bulk", bulk, true);
        assert_eq!(status, 400);
        let search = br#"{"query":{"match_all":{}}}"#;
        let (_, resp) = handle(&conn, "POST", "/docs/_search", search, true);
        assert_eq!(resp["hits"]["total"]["value"], 0);
    }

    #[test]
    fn errors_for_missing_index_and_unsupported_agg() {
        let (_dir, conn) = test_conn();
        let (status, body) = handle(&conn, "POST", "/nope/_search", b"{}", true);
        assert_eq!(status, 404);
        assert_eq!(body["error"]["type"], "index_not_found_exception");
        let mapping = br#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#;
        assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
        // Unknown agg type -> explicit 400 naming it.
        let (status, body) = handle(
            &conn,
            "POST",
            "/docs/_search",
            br#"{"aggs":{"x":{"cardinality":{"field":"title"}}}}"#,
            true,
        );
        assert_eq!(status, 400);
        assert!(body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("cardinality"));
        // Nested aggs -> explicit 400.
        let (status, _) = handle(
            &conn,
            "POST",
            "/docs/_search",
            br#"{"aggs":{"x":{"terms":{"field":"title"},"aggs":{"y":{"sum":{"field":"n"}}}}}}"#,
            true,
        );
        assert_eq!(status, 400);
    }

    #[test]
    fn knn_exact_and_num_candidates_rejected() {
        let (_dir, conn) = test_conn();
        let mapping = br#"{"mappings":{"properties":{"title":{"type":"text"},"emb":{"type":"dense_vector"}}}}"#;
        assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
        let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"a\",\"emb\":[1,0,0,0]}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"b\",\"emb\":[0,1,0,0]}\n";
        assert_eq!(handle(&conn, "POST", "/docs/_bulk", bulk, true).0, 200);
        let search = br#"{"knn":{"field":"emb","query_vector":[1,0,0,0],"k":1},"size":1}"#;
        let (status, resp) = handle(&conn, "POST", "/docs/_search", search, true);
        assert_eq!(status, 200, "{resp}");
        assert_eq!(resp["hits"]["hits"][0]["_id"], "1");
        let approx =
            br#"{"knn":{"field":"emb","query_vector":[1,0,0,0],"k":1,"num_candidates":10}}"#;
        let (status, body) = handle(&conn, "POST", "/docs/_search", approx, true);
        assert_eq!(status, 400);
        assert!(body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("num_candidates"));
    }
}
