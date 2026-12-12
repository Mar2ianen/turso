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
