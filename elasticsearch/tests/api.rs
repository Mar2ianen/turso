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
