//! T23 deterministic Toasty OLTP workload over the embedded Turso driver.
//! Seed is fixed (LCG below); output JSON checksum must be identical
//! across engine arms for the same --rows.

#[derive(Debug, toasty::Model)]
struct User {
    #[key]
    id: i64,
    #[index]
    name: String,
    #[unique]
    email: String,
    age: i64,
}

#[derive(Debug, toasty::Model)]
struct Post {
    #[key]
    id: i64,
    #[index]
    author_id: i64,
    title: String,
    views: i64,
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[tokio::main]
async fn main() -> toasty::Result<()> {
    let rows: i64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20000);
    let db_path = std::env::var("BENCH_DB").unwrap_or_else(|_| ":memory:".to_string());
    if db_path != ":memory:" {
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_path}-wal"));
        let _ = std::fs::remove_file(format!("{db_path}-shm"));
    }
    let driver = if db_path == ":memory:" {
        toasty_driver_turso::Turso::in_memory()
    } else {
        toasty_driver_turso::Turso::file(&db_path)
    };
    let mut db = toasty::Db::builder()
        .models(toasty::models!(User, Post))
        .build(driver)
        .await?;
    db.push_schema().await?;

    let mut rng = Lcg(42);
    // Insert users in transactions of 100.
    let mut id = 0i64;
    while id < rows {
        let mut tx = db.transaction().await?;
        for _ in 0..100.min(rows - id) {
            let age = (rng.next() % 80) as i64 + 18;
            toasty::create!(User {
                id,
                name: format!("user-{id}"),
                email: format!("user{id}@example.com"),
                age,
            })
            .exec(&mut tx)
            .await?;
            id += 1;
        }
        tx.commit().await?;
    }
    // Insert one post per user, batched in transactions of 100.
    let mut pid = 0i64;
    while pid < rows {
        let mut tx = db.transaction().await?;
        for author_id in pid..(pid + 100).min(rows) {
            let views = (rng.next() % 1000) as i64;
            toasty::create!(Post {
                id: author_id,
                author_id,
                title: format!("post-{author_id}"),
                views,
            })
            .exec(&mut tx)
            .await?;
            pid += 1;
        }
        tx.commit().await?;
    }

    let mut checksum: i64 = 0;
    // Point lookups by key.
    for k in 0..1000i64 {
        let uid = (k * 17) % rows;
        let u = User::get_by_id(&mut db, uid).await?;
        checksum = checksum.wrapping_add(u.age).wrapping_mul(31);
    }
    // Unique-email lookups.
    for k in 0..500i64 {
        let uid = (k * 37) % rows;
        let u = User::get_by_email(&mut db, format!("user{uid}@example.com")).await?;
        checksum += u.id;
    }
    // Filtered scans by name.
    for k in 0..200i64 {
        let uid = (k * 91) % rows;
        let found = User::filter_by_name(format!("user-{uid}")).exec(&mut db).await?;
        checksum += found.len() as i64;
    }
    // Indexed relation scans.
    for k in 0..200i64 {
        let uid = (k * 53) % rows;
        let posts = Post::filter_by_author_id(uid).exec(&mut db).await?;
        for p in &posts {
            checksum = checksum.wrapping_add(p.views);
        }
    }
    // Updates through the generated update builder.
    for k in 0..200i64 {
        let uid = (k * 29) % rows;
        Post::filter_by_author_id(uid)
            .update()
            .views(777)
            .exec(&mut db)
            .await?;
    }
    let post_count = Post::all().count().exec(&mut db).await?;
    let user_count = User::all().count().exec(&mut db).await?;
    drop(db);

    // Raw-SQL aggregation phase over the same tables via the turso
    // crate directly: GROUP BY / DISTINCT shapes the fork optimizes
    // (T02 planner, T03 hash agg behind TURSO_HASH_AGG=1).
    let mut agg_checksum: i64 = 0;
    if db_path != ":memory:" {
        let turso_db = turso::Builder::new_local(&db_path)
            .build()
            .await
            .expect("open turso db for aggregation phase");
        let conn = turso_db.connect().expect("connect");
        let queries = [
            "SELECT age, count(*) FROM users GROUP BY age ORDER BY count(*) DESC, age LIMIT 10",
            "SELECT count(DISTINCT age) FROM users",
            "SELECT DISTINCT age FROM users ORDER BY age",
            "SELECT author_id, sum(views) FROM posts GROUP BY author_id ORDER BY author_id LIMIT 100",
            "SELECT count(*) FROM posts WHERE views > 500 GROUP BY author_id % 10",
        ];
        for _ in 0..20 {
            for q in queries {
                let mut rows = conn.query(q, ()).await.expect("agg query");
                while let Some(row) = rows.next().await.expect("agg row") {
                    for i in 0..rows.column_count() {
                        match row.get_value(i).expect("agg value") {
                            turso::Value::Integer(v) => {
                                agg_checksum = agg_checksum.wrapping_add(v).wrapping_mul(31);
                            }
                            turso::Value::Real(v) => {
                                agg_checksum =
                                    agg_checksum.wrapping_add(v as i64).wrapping_mul(31);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    println!(
        "{{\"users\":{user_count},\"posts\":{post_count},\"checksum\":{checksum},\"agg\":{agg_checksum}}}"
    );
    Ok(())
}
