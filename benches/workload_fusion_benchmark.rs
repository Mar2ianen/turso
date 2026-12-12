#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{black_box, criterion_group, criterion_main, Criterion};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion};

use std::sync::Arc;
use turso_core::io::PlatformIO;
use turso_core::{ConnectOpts, Connection, Database, SessionRole};
use turso_sqlite::SqliteDialect;

const SEQUENCE: &[&str] = &[
    "SELECT count(*) FROM events",
    "SELECT service, count(*), sum(v) FROM events GROUP BY service",
    "SELECT service, avg(v) FROM events GROUP BY service",
    "SELECT count(*) FROM events WHERE v > 5000",
    "SELECT service, sum(v) FROM events GROUP BY service ORDER BY sum(v) DESC LIMIT 3",
];

fn setup(enabled: bool) -> Arc<Connection> {
    #[allow(clippy::arc_with_non_send_sync)]
    let io = Arc::new(PlatformIO::new().unwrap());
    let path = format!(
        "/tmp/opencode/workload-fusion-bench-{}-{}.db",
        std::process::id(),
        enabled as u8
    );
    let _ = std::fs::remove_file(&path);
    let db = Database::open_file(io, path.as_str(), Arc::new(SqliteDialect)).unwrap();
    let conn = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    conn.execute("CREATE TABLE events(service TEXT, v INTEGER)")
        .unwrap();
    conn.execute(
        "INSERT INTO events SELECT 'svc-' || (value % 20), value FROM generate_series(1, 200000)",
    )
    .unwrap();
    conn.execute("CREATE INDEX events_service ON events(service)")
        .unwrap();
    conn.set_plan_cache_enabled(enabled);
    conn
}

fn run_sequence(conn: &Arc<Connection>) -> i64 {
    let mut acc = 0i64;
    for sql in SEQUENCE {
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.run_with_row_callback(|row| {
            acc += row.get::<i64>(0).unwrap_or(0);
            Ok(())
        })
        .unwrap();
    }
    acc
}

#[turso_macros::codspeed_criterion_benchmark]
fn bench_workload_fusion(criterion: &mut Criterion) {
    for enabled in [false, true] {
        let conn = setup(enabled);
        let label = if enabled { "cache_on" } else { "cache_off" };
        // Warm once (second run is the cache-hit steady state when on).
        black_box(run_sequence(&conn));
        criterion.bench_function(format!("workload_sequence/{label}").as_str(), |b| {
            b.iter(|| black_box(run_sequence(&conn)));
        });
        eprintln!("plan_cache stats ({label}): {:?}", conn.plan_cache_stats());
    }
}

criterion_group!(benches, bench_workload_fusion);
criterion_main!(benches);
