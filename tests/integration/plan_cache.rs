use crate::common::{limbo_exec_rows, TempDatabase};
use turso_core::Value as CoreValue;

fn enabled_conn(tmp_db: &TempDatabase) -> std::sync::Arc<turso_core::Connection> {
    let conn = tmp_db.connect_limbo();
    conn.set_plan_cache_enabled(true);
    conn
}

#[test]
fn plan_cache_hit_and_param_rebind() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("CREATE TABLE t(a)").unwrap();

    let mut stmt = conn.prepare("SELECT ? + 1").unwrap();
    stmt.bind_at(1.try_into().unwrap(), CoreValue::from_i64(41))
        .unwrap();
    let mut seen = Vec::new();
    stmt.run_with_row_callback(|row| {
        seen.push(row.get::<&CoreValue>(0).unwrap().clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![CoreValue::from_i64(42)]);

    // Same SQL text: plan-cache hit, fresh bindings still apply.
    let mut stmt = conn.prepare("SELECT ? + 1").unwrap();
    stmt.bind_at(1.try_into().unwrap(), CoreValue::from_i64(1))
        .unwrap();
    let mut seen = Vec::new();
    stmt.run_with_row_callback(|row| {
        seen.push(row.get::<&CoreValue>(0).unwrap().clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![CoreValue::from_i64(2)]);
    assert!(conn.plan_cache_stats().hits >= 1, "second prepare must hit");

    // NULL binding through the cached plan.
    let mut stmt = conn.prepare("SELECT ? + 1").unwrap();
    stmt.bind_at(1.try_into().unwrap(), CoreValue::Null)
        .unwrap();
    let mut seen = Vec::new();
    stmt.run_with_row_callback(|row| {
        seen.push(row.get::<&CoreValue>(0).unwrap().clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![CoreValue::Null]);
}

#[test]
fn plan_cache_ddl_invalidation() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("CREATE TABLE t(a)").unwrap();
    conn.execute("INSERT INTO t VALUES (1)").unwrap();
    let rows = limbo_exec_rows(&conn, "SELECT a FROM t");
    assert_eq!(rows.len(), 1);

    conn.execute("DROP TABLE t").unwrap();
    conn.execute("CREATE TABLE t(b)").unwrap();
    conn.execute("INSERT INTO t VALUES (2)").unwrap();
    assert!(
        conn.prepare("SELECT a FROM t").is_err(),
        "stale cached plan must not resurrect dropped column"
    );
    let rows = limbo_exec_rows(&conn, "SELECT b FROM t");
    assert_eq!(rows.len(), 1);
}

#[test]
fn plan_cache_rollback_schema_reuse() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("BEGIN").unwrap();
    conn.execute("CREATE TABLE t(a)").unwrap();
    let _ = limbo_exec_rows(&conn, "SELECT a FROM t");
    conn.execute("ROLLBACK").unwrap();
    conn.execute("CREATE TABLE t(b)").unwrap();
    assert!(
        conn.prepare("SELECT a FROM t").is_err(),
        "cookie reuse after rollback must not serve the old plan"
    );
    let rows = limbo_exec_rows(&conn, "SELECT b FROM t");
    assert_eq!(rows.len(), 0);
}

#[test]
fn plan_cache_count_changes_and_require_where_bump_generation() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("CREATE TABLE t(a)").unwrap();

    // count_changes changes INSERT result shape at translate time.
    let mut stmt = conn.prepare("INSERT INTO t VALUES (1)").unwrap();
    let mut rows = 0;
    stmt.run_with_row_callback(|_| {
        rows += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(rows, 0);
    conn.set_count_changes(true);
    let mut stmt = conn.prepare("INSERT INTO t VALUES (1)").unwrap();
    let mut rows = 0;
    stmt.run_with_row_callback(|_| {
        rows += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(rows, 1, "count_changes flip must not serve the stale plan");

    // dml_require_where rejects bare DELETE at prepare time.
    let mut stmt = conn.prepare("DELETE FROM t").unwrap();
    stmt.run_with_row_callback(|_| Ok(())).unwrap();
    conn.set_dml_require_where(true);
    assert!(
        conn.prepare("DELETE FROM t").is_err(),
        "dml_require_where flip must not serve the stale plan"
    );
}

#[test]
fn plan_cache_volatility_freshness() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    let first = limbo_exec_rows(&conn, "SELECT hex(randomblob(8))");
    let second = limbo_exec_rows(&conn, "SELECT hex(randomblob(8))");
    assert_ne!(
        first, second,
        "cached plan must still evaluate randomblob per execution"
    );
    assert!(conn.plan_cache_stats().hits >= 1);
}

#[test]
fn plan_cache_no_error_caching_and_explain_bypass() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    assert!(conn.prepare("SELECT * FROM missing_table").is_err());
    assert!(conn.prepare("SELECT * FROM missing_table").is_err());
    assert_eq!(
        conn.plan_cache_stats().entries,
        0,
        "compile failures are not cached"
    );

    let before = conn.plan_cache_stats().bypassed;
    let rows = limbo_exec_rows(&conn, "EXPLAIN SELECT 1");
    assert!(!rows.is_empty());
    assert!(
        conn.plan_cache_stats().bypassed > before,
        "EXPLAIN must bypass the cache"
    );
}

#[test]
fn plan_cache_eviction_bound() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    for i in 0..200 {
        let rows = limbo_exec_rows(&conn, &format!("SELECT {i}"));
        assert_eq!(rows.len(), 1);
    }
    let stats = conn.plan_cache_stats();
    assert!(
        stats.entries <= 128,
        "entries {} exceeds bound",
        stats.entries
    );
    assert!(stats.evictions > 0, "evictions must be counted: {stats:?}");
}

#[test]
fn plan_cache_explain_query_plan_bypasses() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    let before = conn.plan_cache_stats().bypassed;
    let rows = limbo_exec_rows(&conn, "EXPLAIN QUERY PLAN SELECT 1");
    assert!(!rows.is_empty());
    assert!(conn.plan_cache_stats().bypassed > before);
    assert_eq!(conn.plan_cache_stats().entries, 0);
}

#[test]
fn plan_cache_insert_select_and_update_from_hit() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("CREATE TABLE src(a INTEGER)").unwrap();
    conn.execute("INSERT INTO src VALUES (1), (2)").unwrap();
    conn.execute("CREATE TABLE dst(a INTEGER)").unwrap();
    for _ in 0..2 {
        let mut stmt = conn.prepare("INSERT INTO dst SELECT a FROM src").unwrap();
        stmt.run_with_row_callback(|_| Ok(())).unwrap();
    }
    assert!(conn.plan_cache_stats().hits >= 1, "INSERT..SELECT must hit");
    let rows = limbo_exec_rows(&conn, "SELECT count(*) FROM dst");
    assert_eq!(rows.len(), 1);

    conn.execute("CREATE TABLE u(a INTEGER, b INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO u VALUES (1, 10)").unwrap();
    for _ in 0..2 {
        let mut stmt = conn
            .prepare("UPDATE dst SET a = u.b FROM u WHERE dst.a = u.a")
            .unwrap();
        stmt.run_with_row_callback(|_| Ok(())).unwrap();
    }
    assert!(conn.plan_cache_stats().hits >= 2, "UPDATE..FROM must hit");
}

#[test]
fn plan_cache_temp_table_reuse() {
    let tmp_db = TempDatabase::new_empty();
    let conn = enabled_conn(&tmp_db);
    conn.execute("CREATE TEMP TABLE tt(x INTEGER)").unwrap();
    conn.execute("INSERT INTO tt VALUES (5)").unwrap();
    let first = limbo_exec_rows(&conn, "SELECT x FROM tt");
    let second = limbo_exec_rows(&conn, "SELECT x FROM tt");
    assert_eq!(first, second);
    assert!(conn.plan_cache_stats().hits >= 1);
}

fn attach_enabled_db() -> TempDatabase {
    TempDatabase::builder()
        .with_opts(turso_core::DatabaseOpts::new().with_attach(true))
        .build()
}

#[test]
fn plan_cache_attached_same_conn_ddl_misses() {
    let tmp_db = attach_enabled_db();
    let conn = enabled_conn(&tmp_db);
    let aux_path = tmp_db
        .path
        .parent()
        .unwrap()
        .join("plan_cache_aux_same.db")
        .to_string_lossy()
        .to_string();
    conn.execute(format!("ATTACH '{aux_path}' AS aux")).unwrap();
    conn.execute("CREATE TABLE aux.t(a INTEGER)").unwrap();
    conn.execute("INSERT INTO aux.t VALUES (1)").unwrap();
    let _ = limbo_exec_rows(&conn, "SELECT a FROM aux.t");
    let _ = limbo_exec_rows(&conn, "SELECT a FROM aux.t");
    let hits_before = conn.plan_cache_stats().hits;
    assert!(hits_before >= 1, "attached select must be cached");

    conn.execute("DROP TABLE aux.t").unwrap();
    conn.execute("CREATE TABLE aux.t(b INTEGER)").unwrap();
    assert!(conn.prepare("SELECT a FROM aux.t").is_err());
    let stats = conn.plan_cache_stats();
    assert_eq!(
        stats.hits, hits_before,
        "attached DDL must miss, not hit a stale plan"
    );
    let rows = limbo_exec_rows(&conn, "SELECT b FROM aux.t");
    assert_eq!(rows.len(), 0);
}

#[test]
fn plan_cache_attached_other_conn_ddl_correct_results() {
    let tmp_db = attach_enabled_db();
    let conn1 = enabled_conn(&tmp_db);
    let conn2 = tmp_db.connect_limbo();
    let aux_path = tmp_db
        .path
        .parent()
        .unwrap()
        .join("plan_cache_aux_other.db")
        .to_string_lossy()
        .to_string();
    conn1
        .execute(format!("ATTACH '{aux_path}' AS aux"))
        .unwrap();
    conn2
        .execute(format!("ATTACH '{aux_path}' AS aux"))
        .unwrap();
    conn1.execute("CREATE TABLE aux.t(a INTEGER)").unwrap();
    conn1.execute("INSERT INTO aux.t VALUES (1)").unwrap();
    let _ = limbo_exec_rows(&conn1, "SELECT a FROM aux.t");
    let _ = limbo_exec_rows(&conn1, "SELECT a FROM aux.t");

    conn2.execute("DROP TABLE aux.t").unwrap();
    conn2.execute("CREATE TABLE aux.t(b INTEGER)").unwrap();
    conn2.execute("INSERT INTO aux.t VALUES (2)").unwrap();

    assert!(
        conn1.prepare("SELECT a FROM aux.t").is_err(),
        "other-connection aux DDL must not serve the dropped column"
    );
    let rows = limbo_exec_rows(&conn1, "SELECT b FROM aux.t");
    assert_eq!(rows.len(), 1);
}
