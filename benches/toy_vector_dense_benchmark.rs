#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{black_box, criterion_group, criterion_main, Criterion};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion};

use std::sync::Arc;
use turso_core::io::PlatformIO;
use turso_core::{ConnectOpts, Database, DatabaseOpts, OpenFlags, SessionRole};
use turso_sqlite::SqliteDialect;

fn pseudo_random_unit(n: usize, seed: u64) -> Vec<f32> {
    let mut state = seed;
    let mut v: Vec<f32> = (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        })
        .collect();
    let norm = v
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    v.iter_mut().for_each(|x| *x = (*x as f64 / norm) as f32);
    v
}

fn vec_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:.6}")).collect();
    format!("vector32('[{}]')", parts.join(","))
}

fn setup_db(path: &str, with_sql: &str, rows: usize, dims: usize) -> Arc<turso_core::Connection> {
    let _ = std::fs::remove_file(path);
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
    let conn = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap();
    conn.execute("CREATE TABLE vectors(id INTEGER PRIMARY KEY, embedding)")
        .unwrap();
    conn.execute(format!(
        "CREATE INDEX vectors_idx ON vectors USING toy_vector_dense (embedding) {with_sql}"
    ))
    .unwrap();
    for i in 0..rows {
        let v = pseudo_random_unit(dims, 1000 + i as u64);
        conn.execute(format!(
            "INSERT INTO vectors VALUES ({}, {})",
            i + 1,
            vec_literal(&v)
        ))
        .unwrap();
    }
    conn
}

fn run_query(conn: &Arc<turso_core::Connection>, sql: &str) -> i64 {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut acc = 0i64;
    stmt.run_with_row_callback(|row| {
        acc += row.get::<i64>(0).unwrap_or(0);
        Ok(())
    })
    .unwrap();
    acc
}

#[turso_macros::codspeed_criterion_benchmark]
fn bench_toy_vector_dense(criterion: &mut Criterion) {
    let rows = 20000usize;
    let dims = 384usize;
    let q = vec_literal(&pseudo_random_unit(dims, 77));
    let dir = std::env::temp_dir().join("t10-dense-bench");
    std::fs::create_dir_all(&dir).unwrap();

    let exact_conn = setup_db(dir.join("exact.db").to_str().unwrap(), "", rows, dims);
    let approx_conn = setup_db(
        dir.join("approx.db").to_str().unwrap(),
        "WITH (oversample = 10, prefix = 128)",
        rows,
        dims,
    );

    let indexed_sql =
        format!("SELECT id FROM vectors ORDER BY vector_distance_cos(embedding, {q}) LIMIT 10");
    let scan_sql = format!(
        "SELECT id FROM vectors NOT INDEXED ORDER BY vector_distance_cos(embedding, {q}) LIMIT 10"
    );
    // Warm the exact/approx prefix caches before timing.
    black_box(run_query(&exact_conn, &indexed_sql));
    black_box(run_query(&approx_conn, &indexed_sql));

    let mut group = criterion.benchmark_group("toy_vector_dense");
    group.bench_function(format!("exact_indexed/{rows}x{dims}"), |b| {
        b.iter(|| black_box(run_query(&exact_conn, &indexed_sql)));
    });
    group.bench_function(format!("approx_indexed/{rows}x{dims}"), |b| {
        b.iter(|| black_box(run_query(&approx_conn, &indexed_sql)));
    });
    group.bench_function(format!("exact_scan/{rows}x{dims}"), |b| {
        b.iter(|| black_box(run_query(&exact_conn, &scan_sql)));
    });
    group.finish();
}

criterion_group!(benches, bench_toy_vector_dense);
criterion_main!(benches);
