//! T23 Readest-shaped workload over the turso crate (the exact SQL
//! shapes tauri-plugin-turso issues in production):
//! - library search DB: search_sections with folded text, LIKE prefilter
//! - FTS index-method copy: CREATE INDEX ... USING fts(text),
//!   fts_match/fts_score ranked queries
//! - PRAGMA wal_checkpoint(TRUNCATE) on close, file-size accounting
//! Deterministic corpus (LCG seed 777); checksums/sizes must match
//! across engine arms.

use turso::{Builder, Value};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const WORDS: &[&str] = &[
    "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "alice", "wonderland",
    "chapter", "paragraph", "story", "reader", "book", "page", "text", "search", "index",
    "library", "river", "mountain", "garden", "silver", "window", "morning", "evening",
    "journey", "letter", "village", "harbor", "winter", "summer", "melody", "shadow",
    "crystal", "emerald", "velvet", "honest", "brave", "gentle", "curious", "silent",
];

fn make_section(rng: &mut Lcg, book: usize, sec: usize) -> String {
    let mut s = String::with_capacity(8200);
    while s.len() < 8000 {
        s.push_str(WORDS[(rng.next() as usize) % WORDS.len()]);
        s.push(' ');
    }
    if (book * 10 + sec) % 7 == 0 {
        s.push_str(" rabbit rabbit ");
    }
    if (book * 10 + sec) % 11 == 0 {
        s.push_str(" 宝玉 宝玉 ");
    }
    s
}

fn file_size(path: &str) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[tokio::main]
async fn main() {
    let like_path = std::env::var("BENCH_LIKE_DB").expect("BENCH_LIKE_DB");
    let fts_path = std::env::var("BENCH_FTS_DB").expect("BENCH_FTS_DB");
    for p in [&like_path, &fts_path] {
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(format!("{p}-wal"));
        let _ = std::fs::remove_file(format!("{p}-shm"));
    }
    let books = 30usize;
    let secs_per_book = 10usize;
    let mut rng = Lcg(777);
    // Pre-generate corpus deterministically.
    let mut corpus: Vec<Vec<String>> = Vec::new();
    for b in 0..books {
        let mut book = Vec::new();
        for s in 0..secs_per_book {
            book.push(make_section(&mut rng, b, s));
        }
        corpus.push(book);
    }

    // ---- LIKE (production library-search shape) ----
    let db = Builder::new_local(&like_path)
        .build()
        .await
        .expect("open like db");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "CREATE TABLE search_meta (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE search_sections (idx INTEGER, label TEXT, text TEXT, folded TEXT);
         CREATE TABLE search_nodes (idx INTEGER, label TEXT);",
    )
    .await
    .expect("schema");
    for (b, book) in corpus.iter().enumerate() {
        conn.execute("BEGIN", ()).await.expect("begin");
        for (s, text) in book.iter().enumerate() {
            let idx = (b * secs_per_book + s) as i64;
            conn.execute(
                "DELETE FROM search_sections WHERE idx = ?",
                [Value::Integer(idx)],
            )
            .await
            .expect("delete section");
            conn.execute(
                "INSERT INTO search_sections (idx, label, text, folded) VALUES (?, ?, ?, ?)",
                [
                    Value::Integer(idx),
                    Value::Text(format!("Chapter {}", s + 1)),
                    Value::Text(text.clone()),
                    Value::Text(text.to_lowercase()),
                ],
            )
            .await
            .expect("insert section");
        }
        // Batched TOC-node inserts (100 rows per statement shape).
        for chunk_start in (0..300).step_by(100) {
            let mut sql = String::from("INSERT INTO search_nodes (idx, label) VALUES ");
            let mut params: Vec<Value> = Vec::new();
            for i in 0..100 {
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str("(?, ?)");
                params.push(Value::Integer((chunk_start + i) as i64));
                params.push(Value::Text(format!("node-{}", chunk_start + i)));
            }
            conn.execute(&sql, params).await.expect("insert nodes");
        }
        conn.execute("COMMIT", ()).await.expect("commit");
    }
    let wal_before = file_size(&format!("{like_path}-wal"));
    let terms = [
        "rabbit", "宝玉", "the", "nonexistentterm", "alice", "crystal", "zebra",
        "wonderland", "silent", "harbor",
    ];
    let mut like_checksum: i64 = 0;
    for _ in 0..10 {
        for term in terms {
            let mut rows = conn
                .query(
                    "SELECT idx, label, text FROM search_sections \
                     WHERE COALESCE(folded, text) LIKE ? ESCAPE '\\'",
                    [Value::Text(format!("%{term}%"))],
                )
                .await
                .expect("like query");
            while let Some(row) = rows.next().await.expect("like row") {
                let idx = match row.get_value(0).expect("idx") {
                    Value::Integer(v) => v,
                    _ => 0,
                };
                let text_len = match row.get_value(2).expect("text") {
                    Value::Text(t) => t.len() as i64,
                    _ => 0,
                };
                like_checksum = like_checksum.wrapping_add(idx).wrapping_mul(31).wrapping_add(text_len);
            }
        }
    }
    let mut cp_rows = conn
        .query("PRAGMA wal_checkpoint(TRUNCATE)", ())
        .await
        .expect("checkpoint");
    while cp_rows.next().await.expect("checkpoint row").is_some() {}
    let like_db_bytes = file_size(&like_path);
    let like_wal_after = file_size(&format!("{like_path}-wal"));
    drop(conn);
    drop(db);

    // ---- FTS index-method copy (Reedy-style ranked search) ----
    let db2 = Builder::new_local(&fts_path)
        .experimental_index_method(true)
        .build()
        .await
        .expect("open fts db");
    let conn2 = db2.connect().expect("connect2");
    conn2
        .execute_batch(
            "CREATE TABLE search_sections (idx INTEGER, label TEXT, text TEXT, folded TEXT);",
        )
        .await
        .expect("fts schema");
    for (b, book) in corpus.iter().enumerate() {
        conn2.execute("BEGIN", ()).await.expect("begin2");
        for (s, text) in book.iter().enumerate() {
            let idx = (b * secs_per_book + s) as i64;
            conn2
                .execute(
                    "INSERT INTO search_sections (idx, label, text, folded) VALUES (?, ?, ?, ?)",
                    [
                        Value::Integer(idx),
                        Value::Text(format!("Chapter {}", s + 1)),
                        Value::Text(text.clone()),
                        Value::Text(text.to_lowercase()),
                    ],
                )
                .await
                .expect("fts insert");
        }
        conn2.execute("COMMIT", ()).await.expect("commit2");
    }
    conn2
        .execute("CREATE INDEX idx_sections_fts ON search_sections USING fts(text)", ())
        .await
        .expect("create fts index");
    let mut fts_checksum: i64 = 0;
    for _ in 0..10 {
        for term in ["rabbit", "alice wonderland", "the", "crystal", "nonexistentterm"] {
            // Terms are fixed workload constants (no quotes/backslashes).
            let sql = format!(
                "SELECT idx, text FROM search_sections WHERE fts_match(text, '{term}') \
                 ORDER BY fts_score(text, '{term}') DESC LIMIT 20"
            );
            let mut rows = conn2.query(&sql, ())
                .await
                .expect("fts query");
            while let Some(row) = rows.next().await.expect("fts row") {
                let idx = match row.get_value(0).expect("idx") {
                    Value::Integer(v) => v,
                    _ => 0,
                };
                fts_checksum = fts_checksum.wrapping_add(idx).wrapping_mul(33);
            }
        }
    }
    let mut cp_rows2 = conn2
        .query("PRAGMA wal_checkpoint(TRUNCATE)", ())
        .await
        .expect("fts checkpoint");
    while cp_rows2.next().await.expect("fts checkpoint row").is_some() {}
    let fts_db_bytes = file_size(&fts_path);
    drop(conn2);
    drop(db2);

    println!(
        "{{\"books\":{books},\"sections\":{},\"like_checksum\":{like_checksum},\"fts_checksum\":{fts_checksum},\"like_db_bytes\":{like_db_bytes},\"fts_db_bytes\":{fts_db_bytes},\"like_wal_before\":{wal_before},\"like_wal_after\":{like_wal_after}}}",
        books * secs_per_book
    );
}
