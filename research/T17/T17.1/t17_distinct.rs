use anyhow::{Context, Result};
use std::{env, time::Instant};
use turso::Builder;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static DHAT_ALLOCATOR: dhat::Alloc = dhat::Alloc;

fn arg(args: &[String], name: &str, fallback: &str) -> String {
    args.windows(2).find(|p| p[0] == name).map(|p| p[1].clone()).unwrap_or_else(|| fallback.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = arg(&args, "--mode", "query");
    let db_path = arg(&args, "--db", "/home/arch/turso-nedobot-lab/bench/t17/db/distinct.db");
    let n: u64 = arg(&args, "--n", "1000000").parse()?;
    let u: u64 = arg(&args, "--u", "1000").parse()?;
    let db = Builder::new_local(&db_path).experimental_index_method(true).experimental_vacuum(true).build().await?;
    let conn = db.connect()?;
    if mode == "prepare" {
        conn.execute_batch("DROP TABLE IF EXISTS t; CREATE TABLE t(id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL);").await?;
        let sql = format!("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < {n}) INSERT INTO t SELECT i, i % {u} FROM seq;");
        let start=Instant::now(); conn.execute_batch(&sql).await?; println!("insert_seconds={:.3}",start.elapsed().as_secs_f64());
        conn.execute_batch("PRAGMA optimize;").await?;
    }
    let index_mode = arg(&args, "--index", "0");
    if index_mode == "1" || index_mode == "create" { conn.execute_batch("CREATE INDEX IF NOT EXISTS t_chat_id ON t(chat_id)").await?; }
    let query = match (arg(&args, "--query", "distinct").as_str(), arg(&args, "--index", "0").as_str()) {
        ("distinct", "1") => "SELECT COUNT(DISTINCT chat_id) FROM t INDEXED BY t_chat_id",
        ("distinct", _) => "SELECT COUNT(DISTINCT chat_id) FROM t",
        ("group", _) => "SELECT COUNT(*) FROM (SELECT chat_id FROM t GROUP BY chat_id)",
        other => anyhow::bail!("unsupported query/index selection: {other:?}"),
    };
    let mut q = conn.query(&format!("EXPLAIN QUERY PLAN {query}"), ()).await?;
    while let Some(row)=q.next().await? { println!("EQP: {}",row.get::<String>(3)?); }
    let mut q = conn.query(&format!("EXPLAIN {query}"), ()).await?;
    while let Some(row)=q.next().await? { println!("EXPLAIN: {} {} {} {}",row.get::<i64>(0)?,row.get::<String>(1).unwrap_or_default(),row.get::<String>(2).unwrap_or_default(),row.get::<String>(3).unwrap_or_default()); }
    let start=Instant::now();
    let mut q = conn.query(query, ()).await?;
    let row=q.next().await?.context("COUNT DISTINCT returned no row")?;
    println!("result={} query_seconds={:.6}",row.get::<i64>(0)?,start.elapsed().as_secs_f64());
    Ok(())
}
