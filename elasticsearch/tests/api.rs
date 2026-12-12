//! T19 slice-1 acceptance tests through the public handler + one
//! real socket smoke test against the built binary.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use turso_core::io::PlatformIO;
use turso_core::{ConnectOpts, Connection, Database, DatabaseOpts, OpenFlags, SessionRole};
use turso_search_http::handle;
use turso_sqlite::SqliteDialect;

fn test_conn(path: &str) -> Arc<Connection> {
    #[allow(clippy::arc_with_non_send_sync)]
    let io = Arc::new(PlatformIO::new().unwrap());
    let opts = DatabaseOpts::new().with_index_method(true);
    let db = Database::open_file_with_flags(
        io,
        path,
        OpenFlags::default(),
        opts,
        None,
        Arc::new(SqliteDialect),
    )
    .unwrap();
    db.connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap()
}

fn setup(conn: &Arc<Connection>) {
    let mapping = br#"{"mappings":{"properties":{"title":{"type":"text"},"n":{"type":"long"},"tag":{"type":"keyword"}}}}"#;
    assert_eq!(handle(conn, "PUT", "/docs", mapping, true).0, 200);
    let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"turso database engine\",\"n\":10,\"tag\":\"a\"}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"turso turso storage\",\"n\":20,\"tag\":\"b\"}\n{\"index\":{\"_id\":\"3\"}}\n{\"title\":\"unrelated words here\",\"n\":30,\"tag\":\"a\"}\n{\"index\":{\"_id\":\"4\"}}\n{\"title\":\"another turso note\",\"n\":40,\"tag\":\"b\"}\n";
    assert_eq!(handle(conn, "POST", "/docs/_bulk", bulk, true).0, 200);
}

fn search(conn: &Arc<Connection>, body: &[u8]) -> (u16, serde_json::Value) {
    handle(conn, "POST", "/docs/_search", body, true)
}

fn ids(resp: &serde_json::Value) -> Vec<String> {
    resp["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn term_range_bool_and_pagination() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    setup(&conn);

    // term on keyword field (exact json_extract equality)
    let (s, r) = search(&conn, br#"{"query":{"term":{"tag":"a"}}}"#);
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["1", "3"]);

    // range on long field
    let (s, r) = search(&conn, br#"{"query":{"range":{"n":{"gte":20,"lt":40}}}}"#);
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["2", "3"]);

    // bool must(source match-ish term) + filter(range) + must_not(term)
    let (s, r) = search(
        &conn,
        br#"{"query":{"bool":{"must":[{"term":{"tag":"b"}}],"filter":[{"range":{"n":{"gte":15}}}],"must_not":[{"term":{"n":20}}]}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["4"]);

    // pagination over match_all: pages disjoint, union = total order by id
    let (s, p1) = search(&conn, br#"{"query":{"match_all":{}},"size":2,"from":0}"#);
    assert_eq!(s, 200, "{p1}");
    let (s, p2) = search(&conn, br#"{"query":{"match_all":{}},"size":2,"from":2}"#);
    assert_eq!(s, 200, "{p2}");
    assert_eq!(p1["hits"]["total"]["value"], 4);
    let mut all = ids(&p1);
    all.extend(ids(&p2));
    assert_eq!(all, vec!["1", "2", "3", "4"]);

    // sort by mapped field desc
    let (s, r) = search(
        &conn,
        br#"{"query":{"match_all":{}},"sort":[{"n":{"order":"desc"}}]}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["4", "3", "2", "1"]);
}

#[test]
fn query_string_subset_and_rejections() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    setup(&conn);
    let (s, r) = search(
        &conn,
        br#"{"query":{"query_string":{"query":"turso AND storage"}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["2"]);
    // fuzzy/wildcard/field-prefix -> explicit 400
    let bads: &[&[u8]] = &[
        br#"{"query":{"query_string":{"query":"turso~1"}}}"#,
        br#"{"query":{"query_string":{"query":"tur*"}}}"#,
        br#"{"query":{"query_string":{"query":"title:turso"}}}"#,
    ];
    for bad in bads {
        let (s, _) = search(&conn, bad);
        assert_eq!(s, 400, "must reject {bad:?}");
    }
    // window cap
    let (s, _) = search(
        &conn,
        br#"{"query":{"match_all":{}},"from":9000,"size":2000}"#,
    );
    assert_eq!(s, 400);
}

#[test]
fn create_conflict_and_persistence_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let conn = test_conn(path.to_str().unwrap());
    setup(&conn);
    let dup = b"{\"index\":{\"_id\":\"9\"}}\n{\"title\":\"x\",\"n\":1,\"tag\":\"z\"}\n";
    assert_eq!(handle(&conn, "POST", "/docs/_bulk", dup, true).0, 200);
    let create_dup = b"{\"create\":{\"_id\":\"9\"}}\n{\"title\":\"y\"}\n";
    let (s, r) = handle(&conn, "POST", "/docs/_bulk", create_dup, true);
    assert_eq!(s, 409, "{r}");

    // Reopen the same file with a fresh connection: docs searchable.
    drop(conn);
    let conn2 = test_conn(path.to_str().unwrap());
    let (s, r) = search(&conn2, br#"{"query":{"match":{"title":"storage"}}}"#);
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r), vec!["2"]);
}

#[test]
fn socket_smoke_real_http() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sock.db");
    // Reserve a free port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let bin = env!("CARGO_BIN_EXE_tursodb-search-http");
    let mut child = std::process::Command::new(bin)
        .args([
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--db",
            db_path.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn server");
    let req = |method: &str, path: &str, body: &str| -> String {
        let mut last_err = None;
        for _ in 0..50 {
            match TcpStream::connect(format!("127.0.0.1:{port}")) {
                Ok(mut stream) => {
                    let request = format!(
                        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(request.as_bytes()).unwrap();
                    let mut resp = String::new();
                    stream.read_to_string(&mut resp).unwrap();
                    return resp;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        panic!("server never accepted: {last_err:?}");
    };
    let create = req(
        "PUT",
        "/docs",
        r#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#,
    );
    assert!(create.contains("200"), "{create}");
    let bulk = req(
        "POST",
        "/docs/_bulk",
        "{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"hello turso\"}\n",
    );
    assert!(bulk.contains("200"), "{bulk}");
    let search_resp = req(
        "POST",
        "/docs/_search",
        r#"{"query":{"match":{"title":"turso"}}}"#,
    );
    assert!(search_resp.contains("200"), "{search_resp}");
    assert!(search_resp.contains("\"_id\":\"1\""), "{search_resp}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn match_plus_term_residual_and_score_sort() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    setup(&conn);
    // match + term residual: docs 1,2 match "turso"; tag=b keeps only 2.
    let (s, r) = search(
        &conn,
        br#"{"query":{"bool":{"must":[{"match":{"title":"turso"}},{"term":{"tag":"b"}}]}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    // Docs 2 and 4 both match "turso" and carry tag=b; doc 2 ranks first.
    assert_eq!(ids(&r), vec!["2", "4"]);
    // _score sort with match is accepted (asc reverses BM25 order).
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"sort":[{"_score":{"order":"asc"}}]}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["hits"]["total"]["value"], 3);
    // _score sort without a match query is an explicit 400.
    let (s, r) = search(
        &conn,
        br#"{"query":{"match_all":{}},"sort":[{"_score":{"order":"desc"}}]}"#,
    );
    assert_eq!(s, 400, "{r}");
    // highlight is rejected, not ignored.
    let (s, r) = search(
        &conn,
        br#"{"query":{"match_all":{}},"highlight":{"fields":{"title":{}}}}"#,
    );
    assert_eq!(s, 400, "{r}");
    assert!(r["error"]["reason"].as_str().unwrap().contains("highlight"));
    // from overflow must be a clean 400, not a panic/wrap.
    let (s, _) = search(
        &conn,
        br#"{"query":{"match_all":{}},"from":9223372036854775807,"size":10}"#,
    );
    assert_eq!(s, 400);
}

#[test]
fn knn_pagination_and_field_validation() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    let mapping =
        br#"{"mappings":{"properties":{"title":{"type":"text"},"emb":{"type":"dense_vector"}}}}"#;
    assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
    let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"a\",\"emb\":[1,0,0,0]}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"b\",\"emb\":[0,1,0,0]}\n{\"index\":{\"_id\":\"3\"}}\n{\"title\":\"c\",\"emb\":[0,0,1,0]}\n";
    assert_eq!(handle(&conn, "POST", "/docs/_bulk", bulk, true).0, 200);
    // wrong field name -> 400
    let (s, _) = search(
        &conn,
        br#"{"knn":{"field":"nope","query_vector":[1,0,0,0],"k":2}}"#,
    );
    assert_eq!(s, 400);
    // combined query+knn -> fused RRF (hybrid slice), not an error.
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"a"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":2}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert!(!ids(&r).is_empty());
    // page beyond candidates: empty hits but total = min(k, N) = 2
    let (s, r) = search(
        &conn,
        br#"{"knn":{"field":"emb","query_vector":[1,0,0,0],"k":2},"from":10,"size":2}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["hits"]["total"]["value"], 2);
    assert_eq!(r["hits"]["hits"].as_array().unwrap().len(), 0);
}

#[test]
fn token_env_missing_fails_startup() {
    let bin = env!("CARGO_BIN_EXE_tursodb-search-http");
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["--token-env", "TURSODB_ES_TEST_TOKEN_DEFINITELY_UNSET"])
        .env_remove("TURSODB_ES_TEST_TOKEN_DEFINITELY_UNSET")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(!status.success(), "missing token env must fail startup");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "server should have exited on missing token env"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn concurrent_socket_requests_are_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("conc.db");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let bin = env!("CARGO_BIN_EXE_tursodb-search-http");
    let mut child = std::process::Command::new(bin)
        .args([
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--db",
            db_path.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn server");
    let req = move |method: &str, path: &str, body: &str| -> (u16, String) {
        for _ in 0..50 {
            match TcpStream::connect(format!("127.0.0.1:{port}")) {
                Ok(mut stream) => {
                    let request = format!(
                        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(request.as_bytes()).unwrap();
                    let mut resp = String::new();
                    stream.read_to_string(&mut resp).unwrap();
                    let status: u16 = resp
                        .split_whitespace()
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    return (status, resp);
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
        panic!("server never accepted");
    };
    assert_eq!(
        req(
            "PUT",
            "/docs",
            r#"{"mappings":{"properties":{"title":{"type":"text"}}}}"#
        )
        .0,
        200
    );
    // Writer thread: one atomic bulk of 50 docs. Reader thread: repeated
    // searches must all succeed (200) and only ever observe 0 or 50 docs
    // (never a partial bulk, never a transaction-state error).
    let writer = std::thread::spawn(move || {
        let mut lines = String::new();
        for i in 0..50 {
            lines.push_str(&format!(
                "{{\"index\":{{\"_id\":\"{i}\"}}}}\n{{\"title\":\"doc {i} turso\"}}\n"
            ));
        }
        req("POST", "/docs/_bulk", &lines)
    });
    let mut totals = Vec::new();
    for _ in 0..30 {
        let (s, resp) = req(
            "POST",
            "/docs/_search",
            r#"{"query":{"match_all":{}},"size":1}"#,
        );
        assert_eq!(s, 200, "{resp}");
        let v: serde_json::Value =
            serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        totals.push(v["hits"]["total"]["value"].as_i64().unwrap());
    }
    let (s, resp) = writer.join().unwrap();
    assert_eq!(s, 200, "{resp}");
    assert!(
        totals.iter().all(|t| *t == 0 || *t == 50),
        "reader must never observe a partial bulk: {totals:?}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn aggregations_terms_metric_and_filtered() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    setup(&conn);
    // setup(): n=10/tag a, 20/b, 30/a, 40/b (docs 1..4)
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggs":{"by_tag":{"terms":{"field":"tag"}},"avg_n":{"avg":{"field":"n"}},"sum_n":{"sum":{"field":"n"}},"min_n":{"min":{"field":"n"}},"max_n":{"max":{"field":"n"}},"cnt":{"value_count":{"field":"n"}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    let aggs = &r["aggregations"];
    assert_eq!(aggs["by_tag"]["buckets"][0]["key"], "a");
    assert_eq!(aggs["by_tag"]["buckets"][0]["doc_count"], 2);
    assert_eq!(aggs["by_tag"]["buckets"][1]["key"], "b");
    assert_eq!(aggs["by_tag"]["sum_other_doc_count"], 0);
    assert_eq!(aggs["avg_n"]["value"], 25.0);
    assert_eq!(aggs["sum_n"]["value"], 100);
    assert_eq!(aggs["min_n"]["value"], 10);
    assert_eq!(aggs["max_n"]["value"], 40);
    assert_eq!(aggs["cnt"]["value"], 4);

    // terms size truncates buckets; sum_other_doc_count reflects the rest.
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggs":{"by_tag":{"terms":{"field":"tag","size":1}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(
        r["aggregations"]["by_tag"]["buckets"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(r["aggregations"]["by_tag"]["sum_other_doc_count"], 2);

    // Filtered by query: match "turso" hits docs 1,2,4 (titles with turso).
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"size":0,"aggs":{"by_tag":{"terms":{"field":"tag"}},"avg_n":{"avg":{"field":"n"}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    let buckets = r["aggregations"]["by_tag"]["buckets"].as_array().unwrap();
    let a_count = buckets
        .iter()
        .find(|b| b["key"] == "a")
        .map(|b| b["doc_count"].as_i64().unwrap());
    let b_count = buckets
        .iter()
        .find(|b| b["key"] == "b")
        .map(|b| b["doc_count"].as_i64().unwrap());
    assert_eq!(a_count, Some(1));
    assert_eq!(b_count, Some(2));
    // avg over matched docs 1(n=10),2(20),4(40) = 70/3
    assert!((r["aggregations"]["avg_n"]["value"].as_f64().unwrap() - 70.0 / 3.0).abs() < 1e-9);

    // metric agg over absent field -> null value, not an error.
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggs":{"x":{"avg":{"field":"nosuchfield"}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["aggregations"]["x"]["value"], serde_json::Value::Null);
}

#[test]
fn aggregations_review_cases() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    setup(&conn);
    // _key asc is primary even though counts tie/invert: with unequal
    // counts (a=2 via setup, plus one more b doc), _key asc returns
    // a,b while _count desc would return b,a first.
    let bulk = b"{\"index\":{\"_id\":\"5\"}}\n{\"title\":\"extra\",\"n\":50,\"tag\":\"b\"}\n";
    assert_eq!(handle(&conn, "POST", "/docs/_bulk", bulk, true).0, 200);
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggs":{"by_tag":{"terms":{"field":"tag","order":{"_key":"asc"}}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    let buckets = r["aggregations"]["by_tag"]["buckets"].as_array().unwrap();
    assert_eq!(buckets[0]["key"], "a", "_key asc must be primary");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["doc_count"], 3);

    // Invalid direction / non-integer size / unknown terms option -> 400.
    for bad in [
        br#"{"size":0,"aggs":{"x":{"terms":{"field":"tag","order":{"_key":"descc"}}}}}"# as &[u8],
        br#"{"size":0,"aggs":{"x":{"terms":{"field":"tag","size":"ten"}}}}"#,
        br#"{"size":0,"aggs":{"x":{"terms":{"field":"tag","include":"a"}}}}"#,
        br#"{"size":0,"aggs":{"x":{"sum":{"field":"n","bogus":1}}}}"#,
    ] {
        let (s, _) = search(&conn, bad);
        assert_eq!(s, 400, "must reject {bad:?}");
    }
    // Array order form accepted.
    let (s, _) = search(
        &conn,
        br#"{"size":0,"aggs":{"x":{"terms":{"field":"tag","order":[{"_key":"desc"}]}}}}"#,
    );
    assert_eq!(s, 200);

    // sum over empty filtered set is 0.0 (ES), avg is null.
    let (s, r) = search(
        &conn,
        br#"{"query":{"term":{"tag":"zzz"}},"size":0,"aggs":{"s":{"sum":{"field":"n"}},"a":{"avg":{"field":"n"}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["aggregations"]["s"]["value"], 0);
    assert_eq!(r["aggregations"]["a"]["value"], serde_json::Value::Null);

    // terms missing bucket + min_doc_count.
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggs":{"x":{"terms":{"field":"nosuch","missing":"M","min_doc_count":5}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(
        r["aggregations"]["x"]["buckets"].as_array().unwrap().len(),
        1
    );
    assert_eq!(r["aggregations"]["x"]["buckets"][0]["key"], "M");

    // Empty aggs object -> response still carries "aggregations": {}.
    let (s, r) = search(&conn, br#"{"size":0,"aggs":{}}"#);
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["aggregations"], serde_json::json!({}));
    // "aggregations" alias works too.
    let (s, r) = search(
        &conn,
        br#"{"size":0,"aggregations":{"s":{"sum":{"field":"n"}}}}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["aggregations"]["s"]["value"], 150);
}

#[test]
fn hybrid_query_knn_matches_rrf_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    let mapping =
        br#"{"mappings":{"properties":{"title":{"type":"text"},"emb":{"type":"dense_vector"}}}}"#;
    assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
    // Docs: 1 strong BM25 + exact vector, 2 weak BM25 + weak vector,
    // 3 no BM25 term + exact vector, 4 neither top.
    let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"turso turso turso\",\"emb\":[1,0,0,0]}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"turso\",\"emb\":[0,1,0,0]}\n{\"index\":{\"_id\":\"3\"}}\n{\"title\":\"other words\",\"emb\":[1,0,0,0]}\n{\"index\":{\"_id\":\"4\"}}\n{\"title\":\"turso x\",\"emb\":[0,0,1,0]}\n";
    assert_eq!(handle(&conn, "POST", "/docs/_bulk", bulk, true).0, 200);

    // Branch lists through the public API (branch_k = max(k=2, from+size=10) = 10).
    let (s, bm) = search(&conn, br#"{"query":{"match":{"title":"turso"}},"size":10}"#);
    assert_eq!(s, 200, "{bm}");
    let (s, dn) = search(
        &conn,
        br#"{"knn":{"field":"emb","query_vector":[1,0,0,0],"k":10},"size":10}"#,
    );
    assert_eq!(s, 200, "{dn}");
    let mut fused: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for (i, id) in ids(&bm).iter().enumerate() {
        *fused.entry(id.clone()).or_default() += 1.0 / (60.0 + i as f64 + 1.0);
    }
    for (i, id) in ids(&dn).iter().enumerate() {
        *fused.entry(id.clone()).or_default() += 1.0 / (60.0 + i as f64 + 1.0);
    }
    let mut want: Vec<(String, f64)> = fused.into_iter().collect();
    want.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":10},"size":10}"#,
    );
    assert_eq!(s, 200, "{r}");
    let got = ids(&r);
    let want_ids: Vec<String> = want.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(got, want_ids, "hybrid fused order must match RRF oracle");
    assert_eq!(r["hits"]["total"]["value"], want.len() as i64);
    for (hit, (_, ws)) in r["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .zip(want.iter())
    {
        let gs = hit["_score"].as_f64().unwrap();
        assert!((gs - ws).abs() < 1e-12, "rrf score {gs} vs {ws}");
    }
}

#[test]
fn hybrid_empty_page_total_and_k0() {
    let dir = tempfile::tempdir().unwrap();
    let conn = test_conn(dir.path().join("t.db").to_str().unwrap());
    let mapping =
        br#"{"mappings":{"properties":{"title":{"type":"text"},"emb":{"type":"dense_vector"}}}}"#;
    assert_eq!(handle(&conn, "PUT", "/docs", mapping, true).0, 200);
    let bulk = b"{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"turso turso\",\"emb\":[1,0,0,0]}\n{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"turso\",\"emb\":[0,1,0,0]}\n{\"index\":{\"_id\":\"3\"}}\n{\"title\":\"other\",\"emb\":[1,0,0,0]}\n";
    assert_eq!(handle(&conn, "POST", "/docs/_bulk", bulk, true).0, 200);

    // Beyond-end page: empty hits but total = fused union size (3:
    // bm25 {1,2} ∪ dense {1,3,2}).
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":10},"from":50,"size":10}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["hits"]["total"]["value"], 3);
    assert_eq!(r["hits"]["hits"].as_array().unwrap().len(), 0);

    // size=0: empty hits, correct total.
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":10},"size":0}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["hits"]["total"]["value"], 3);

    // Explicit k=0: honoured as empty candidate set (matches knn-only).
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":0},"size":10}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["hits"]["total"]["value"], 0);
    assert_eq!(r["hits"]["hits"].as_array().unwrap().len(), 0);

    // Residual term inside hybrid query filters the BM25 branch only:
    // bool must(match turso) + term(title-ish n/a) — use tag-free corpus:
    // term on title via json_extract equality is exact-text; use bool
    // must match + must term on a field present in doc 1 only via title
    // exact string "turso turso".
    let (s, r) = search(
        &conn,
        br#"{"query":{"bool":{"must":[{"match":{"title":"turso"}},{"term":{"title":"turso turso"}}]}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":10},"size":10}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(ids(&r)[0], "1");

    // k widening: k=1 but size=10 -> branch depth widens to 10, so the
    // dense-only doc 3 (dense rank 2) still appears in fused results.
    let (s, r) = search(
        &conn,
        br#"{"query":{"match":{"title":"turso"}},"knn":{"field":"emb","query_vector":[1,0,0,0],"k":1},"size":10}"#,
    );
    assert_eq!(s, 200, "{r}");
    assert!(
        ids(&r).iter().any(|i| i == "3"),
        "widened branch must include doc 3: {r}"
    );
}
