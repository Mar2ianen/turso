//! T17 slice-1 boundary tests: pin what execution state is (and is
//! not) shared across statement resets / reprepares, plus the
//! advice-only workload linter. These tests pass on today's engine
//! and are the regression net any future fusion slice must keep
//! green (see fork-work/reports/T17-query-fusion.md).

use std::sync::Arc;

use turso_core::workload_linter::{lint_workload, WorkloadFindingKind};
use turso_core::Value as CoreValue;
use turso_sqlite::SqliteDialect;

use crate::common::{limbo_exec_rows, TempDatabase};

/// Enables hash aggregation (`TURSO_HASH_AGG=1`) for the scope of a test
/// and restores the previous value on drop (pattern from test_hash_agg.rs).
struct HashAggEnvGuard(Option<std::ffi::OsString>);

impl HashAggEnvGuard {
    fn enable() -> Self {
        let previous = std::env::var_os("TURSO_HASH_AGG");
        std::env::set_var("TURSO_HASH_AGG", "1");
        Self(previous)
    }
    fn disable() -> Self {
        let previous = std::env::var_os("TURSO_HASH_AGG");
        std::env::remove_var("TURSO_HASH_AGG");
        Self(previous)
    }
}

impl Drop for HashAggEnvGuard {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => std::env::set_var("TURSO_HASH_AGG", value),
            None => std::env::remove_var("TURSO_HASH_AGG"),
        }
    }
}

fn run_collect(conn: &Arc<turso_core::Connection>, sql: &str) -> Vec<Vec<CoreValue>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let ncols = stmt.num_columns();
    let mut rows = Vec::new();
    stmt.run_with_row_callback(|row| {
        rows.push(
            (0..ncols)
                .map(|i| row.get::<&CoreValue>(i).unwrap().clone())
                .collect(),
        );
        Ok(())
    })
    .unwrap();
    rows
}

#[test]
fn fusion_boundary_reset_recomputes_after_insert() {
    let _hash = HashAggEnvGuard::enable();
    let tmp_db = TempDatabase::new_empty();
    let conn = tmp_db.connect_limbo();
    conn.execute("CREATE TABLE stats(grp INT, v INT)").unwrap();
    conn.execute("INSERT INTO stats VALUES (1, 10), (1, 20), (2, 5)")
        .unwrap();

    // ORDER BY <agg> keeps the hash path eligible (see test_hash_agg).
    let mut stmt = conn
        .prepare("SELECT grp, sum(v) FROM stats GROUP BY grp ORDER BY sum(v) DESC")
        .unwrap();
    let collect = |stmt: &mut turso_core::Statement| {
        let mut out = Vec::new();
        stmt.run_with_row_callback(|row| {
            out.push((row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()));
            Ok(())
        })
        .unwrap();
        out
    };
    assert_eq!(collect(&mut stmt), vec![(1, 30), (2, 5)]);

    // Reset + new group: the same prepared statement must recompute,
    // never serve the previous execution's hash-agg state.
    stmt.reset().unwrap();
    conn.execute("INSERT INTO stats VALUES (3, 100)").unwrap();
    assert_eq!(collect(&mut stmt), vec![(3, 100), (1, 30), (2, 5)]);

    // Sorter path (hash agg off) has the same boundary.
    drop(stmt);
    let _no_hash = HashAggEnvGuard::disable();
    let mut stmt = conn
        .prepare("SELECT grp, sum(v) FROM stats GROUP BY grp ORDER BY grp")
        .unwrap();
    assert_eq!(collect(&mut stmt), vec![(1, 30), (2, 5), (3, 100)]);
    stmt.reset().unwrap();
    conn.execute("INSERT INTO stats VALUES (3, 1)").unwrap();
    assert_eq!(collect(&mut stmt), vec![(1, 30), (2, 5), (3, 101)]);
}

#[test]
fn fusion_boundary_reset_after_delete_all_spill_shape() {
    let _hash = HashAggEnvGuard::enable();
    let tmp_db = TempDatabase::new_empty();
    let conn = tmp_db.connect_limbo();
    conn.execute("CREATE TABLE spill_test(grp INT, v INT)")
        .unwrap();
    // 500 groups x 10 rows: exceeds the debug hash budget (spill shape
    // from test_hash_agg_spill), so hash state is spilled to disk.
    for g in 0..500 {
        let vals: Vec<String> = (0..10).map(|v| format!("({g}, {})", g * 10 + v)).collect();
        conn.execute(format!("INSERT INTO spill_test VALUES {}", vals.join(",")))
            .unwrap();
    }
    let mut stmt = conn
        .prepare("SELECT grp, sum(v) FROM spill_test GROUP BY grp ORDER BY sum(v) DESC LIMIT 3")
        .unwrap();
    let count = {
        let mut southwest = 0;
        stmt.run_with_row_callback(|_| {
            southwest += 1;
            Ok(())
        })
        .unwrap();
        southwest
    };
    assert_eq!(count, 3);
    stmt.reset().unwrap();
    conn.execute("DELETE FROM spill_test").unwrap();
    let mut rows = 0;
    stmt.run_with_row_callback(|_| {
        rows += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(rows, 0, "spilled hash state must not survive reset");
}

#[test]
fn fusion_boundary_plan_cache_hit_sees_fresh_data() {
    let tmp_db = TempDatabase::new_empty();
    let conn = tmp_db.connect_limbo();
    conn.set_plan_cache_enabled(true);
    conn.execute("CREATE TABLE t(grp INT, v INT)").unwrap();
    conn.execute("INSERT INTO t VALUES (1, 10), (2, 20)")
        .unwrap();

    let first = limbo_exec_rows(&conn, "SELECT grp, sum(v) FROM t GROUP BY grp ORDER BY grp");
    let _ = limbo_exec_rows(&conn, "SELECT grp, sum(v) FROM t GROUP BY grp ORDER BY grp");
    assert!(conn.plan_cache_stats().hits >= 1, "second prepare must hit");

    conn.execute("INSERT INTO t VALUES (1, 5), (3, 7)").unwrap();
    let after = limbo_exec_rows(&conn, "SELECT grp, sum(v) FROM t GROUP BY grp ORDER BY grp");
    assert_ne!(first, after, "cached plan must not serve stale aggregates");
    assert_eq!(after.len(), 3);

    // Parameterized GROUP BY through the cached plan: rebinds apply.
    let sql = "SELECT grp, sum(v) FROM t WHERE v > ? GROUP BY grp ORDER BY grp";
    let run_bound = |threshold: i64| {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.bind_at(1.try_into().unwrap(), CoreValue::from_i64(threshold))
            .unwrap();
        let mut out = Vec::new();
        stmt.run_with_row_callback(|row| {
            out.push((row.get::<i64>(0).unwrap(), row.get::<i64>(1).unwrap()));
            Ok(())
        })
        .unwrap();
        out
    };
    assert_eq!(run_bound(0), vec![(1, 15), (2, 20), (3, 7)]);
    assert_eq!(run_bound(15), vec![(2, 20)]);
}

#[test]
fn fusion_boundary_json_reset_sees_new_document() {
    let tmp_db = TempDatabase::new_empty();
    let conn = tmp_db.connect_limbo();
    conn.execute("CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT)")
        .unwrap();
    conn.execute("INSERT INTO docs VALUES (1, '{\"a\": {\"b\": 1}}')")
        .unwrap();
    let mut stmt = conn
        .prepare("SELECT json_extract(body, '$.a.b') FROM docs WHERE id = 1")
        .unwrap();
    let read = |stmt: &mut turso_core::Statement| {
        let mut out = None;
        stmt.run_with_row_callback(|row| {
            out = Some(row.get::<i64>(0).unwrap());
            Ok(())
        })
        .unwrap();
        out.unwrap()
    };
    assert_eq!(read(&mut stmt), 1);
    stmt.reset().unwrap();
    conn.execute("UPDATE docs SET body = '{\"a\": {\"b\": 42}}' WHERE id = 1")
        .unwrap();
    assert_eq!(
        read(&mut stmt),
        42,
        "JSON cache documents must not survive reset"
    );
}

#[test]
fn fusion_boundary_ivm_reflects_commit_not_rollback() {
    let opts = turso_core::DatabaseOpts::new().with_views(true);
    let tmp_db = TempDatabase::builder().with_opts(opts).build();
    let conn = tmp_db.connect_limbo();
    conn.execute("CREATE TABLE base(grp INT, v INT)").unwrap();
    conn.execute(
        "CREATE MATERIALIZED VIEW stats_view AS \
         SELECT grp, sum(v) AS total FROM base GROUP BY grp",
    )
    .unwrap();
    conn.execute("INSERT INTO base VALUES (1, 10), (1, 20), (2, 5)")
        .unwrap();
    let view = |conn: &Arc<turso_core::Connection>| {
        limbo_exec_rows(conn, "SELECT grp, total FROM stats_view ORDER BY grp")
    };
    assert_eq!(view(&conn).len(), 2);

    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO base VALUES (1, 1000)").unwrap();
    conn.execute("ROLLBACK").unwrap();
    assert_eq!(
        view(&conn),
        vec![
            vec![
                rusqlite::types::Value::Integer(1),
                rusqlite::types::Value::Integer(30)
            ],
            vec![
                rusqlite::types::Value::Integer(2),
                rusqlite::types::Value::Integer(5)
            ],
        ],
        "rolled-back write must not leak into the materialized view"
    );

    conn.execute("INSERT INTO base VALUES (1, 1000)").unwrap();
    assert_eq!(
        view(&conn),
        vec![
            vec![
                rusqlite::types::Value::Integer(1),
                rusqlite::types::Value::Integer(1030)
            ],
            vec![
                rusqlite::types::Value::Integer(2),
                rusqlite::types::Value::Integer(5)
            ],
        ],
        "committed write must reach the materialized view"
    );
}

#[test]
fn linter_groups_and_skips_correctly() {
    let report = lint_workload(
        &SqliteDialect,
        &[
            "SELECT service, count(*) FROM events GROUP BY service",
            "SELECT service, sum(v) FROM events GROUP BY service",
            "SELECT user_id, count(*) FROM events GROUP BY user_id",
            "SELECT * FROM events WHERE ts > 10",
            "SELECT randomblob(4) FROM events",
            "INSERT INTO events VALUES (1)",
            "SELEC broken",
        ],
    );
    assert_eq!(report.findings.len(), 1, "{report:?}");
    let f = &report.findings[0];
    assert_eq!(
        f.kind,
        WorkloadFindingKind::SimultaneousAggregationCandidate
    );
    assert_eq!(f.statements, vec![0, 1]);
    assert_eq!(report.skipped_volatile, vec![4]);
    assert_eq!(report.skipped_non_select, vec![5]);
    assert_eq!(report.parse_errors, vec![6]);
}

#[test]
fn linter_is_advice_only_no_execution_effect() {
    let tmp_db = TempDatabase::new_empty();
    let conn = tmp_db.connect_limbo();
    conn.set_plan_cache_enabled(true);
    conn.execute("CREATE TABLE events(service TEXT, v INT)")
        .unwrap();
    conn.execute("INSERT INTO events VALUES ('a', 1), ('a', 2), ('b', 3)")
        .unwrap();
    let sqls = [
        "SELECT service, count(*) FROM events GROUP BY service",
        "SELECT service, sum(v) FROM events GROUP BY service",
    ];
    let before = run_collect(&conn, "SELECT count(*) FROM events");
    let stats_before = conn.plan_cache_stats();
    let report = lint_workload(&SqliteDialect, &sqls);
    assert_eq!(report.findings.len(), 1);
    // Nothing executed: no plan-cache entries created by linting.
    assert_eq!(conn.plan_cache_stats().entries, stats_before.entries);
    let after = run_collect(&conn, "SELECT count(*) FROM events");
    assert_eq!(before, after);
}

#[test]
fn linter_repeated_scan_render_and_multi_statement_tail() {
    use turso_core::workload_linter::render_advice;
    let report = lint_workload(
        &SqliteDialect,
        &[
            "SELECT * FROM events WHERE ts > 10",
            "SELECT * FROM events WHERE service = 'svc'",
            "SELECT date('now') FROM events",
            "SELECT * FROM events; SELECT * FROM events",
        ],
    );
    assert_eq!(report.findings.len(), 1, "{report:?}");
    assert_eq!(
        report.findings[0].kind,
        WorkloadFindingKind::RepeatedScanCandidate
    );
    assert_eq!(report.findings[0].statements, vec![0, 1]);
    assert_eq!(report.skipped_volatile, vec![2]);
    assert_eq!(
        report.parse_errors,
        vec![3],
        "multi-statement tail must be reported"
    );
    let advice = render_advice(&report);
    assert!(advice.contains("repeatedly scan"), "{advice}");
}
