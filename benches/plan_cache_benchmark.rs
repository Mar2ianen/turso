#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{black_box, criterion_group, criterion_main, Criterion};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion};

use std::sync::Arc;
use turso_core::io::PlatformIO;
use turso_core::{ConnectOpts, Connection, Database, SessionRole};
use turso_sqlite::SqliteDialect;

fn setup(enabled: bool) -> Arc<Connection> {
    #[allow(clippy::arc_with_non_send_sync)]
    let io = Arc::new(PlatformIO::new().unwrap());
    let path = format!(
        "/tmp/opencode/plan-cache-bench-{}-{}.db",
        std::process::id(),
        enabled as u8
    );
    let _ = std::fs::remove_file(&path);
    let db = Database::open_file(io, path.as_str(), Arc::new(SqliteDialect)).unwrap();
    let conn = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    conn.execute("CREATE TABLE events(ts INTEGER, service TEXT, v INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO events SELECT value, 'svc', value FROM generate_series(1, 10000)")
        .unwrap_or_else(|_| {
            // generate_series may be unavailable: fall back to a few literal rows.
            let _ = conn.execute("INSERT INTO events VALUES (1, 'svc', 1), (2, 'svc', 2)");
        });
    conn.set_plan_cache_enabled(enabled);
    conn
}

#[turso_macros::codspeed_criterion_benchmark]
fn bench_plan_cache(criterion: &mut Criterion) {
    let sql = "SELECT count(*) FROM events WHERE ts > 100 AND service = 'svc'";
    for enabled in [false, true] {
        let conn = setup(enabled);
        let label = if enabled { "on" } else { "off" };
        criterion.bench_function(format!("plan_cache_prepare/{label}").as_str(), |b| {
            b.iter(|| {
                let stmt = conn.prepare(sql).unwrap();
                black_box(stmt);
            });
        });
        criterion.bench_function(
            format!("plan_cache_prepare_execute/{label}").as_str(),
            |b| {
                b.iter(|| {
                    let mut stmt = conn.prepare(sql).unwrap();
                    let mut seen = 0u64;
                    stmt.run_with_row_callback(|row| {
                        seen += row.get::<i64>(0).unwrap_or(0).max(0) as u64;
                        Ok(())
                    })
                    .unwrap();
                    black_box(seen);
                });
            },
        );
        if enabled {
            eprintln!("plan_cache stats: {:?}", conn.plan_cache_stats());
        }
    }
}

criterion_group!(benches, bench_plan_cache);
criterion_main!(benches);
