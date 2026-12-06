use anyhow::Result;
use std::time::Instant;
use turso::Builder;

#[tokio::main]
async fn main() -> Result<()> {
    let db = Builder::new_local(":memory:").build().await?;
    let conn = db.connect()?;
    conn.execute("CREATE TABLE d(j)", ()).await?;
    for n in [4usize, 16, 128, 4096, 65536, 1_000_000] {
        let mut doc = String::with_capacity(n.saturating_mul(20));
        doc.push('{');
        for i in 0..n {
            if i > 0 { doc.push(','); }
            doc.push_str(&format!("\"k{i:08}\":{i}"));
        }
        doc.push('}');
        let target = format!("$.k{:08}", n - 1);
        let reps = if n >= 65536 { 100i64 } else { 1000i64 };
        for (kind, insert) in [("text", "INSERT INTO d VALUES(?1)"), ("jsonb", "INSERT INTO d VALUES(jsonb(?1))")] {
            conn.execute("DELETE FROM d", ()).await?;
            conn.execute(insert, [doc.as_str()]).await?;
            let mut size_query = conn.query("SELECT length(j) FROM d", ()).await?;
            let stored_bytes = size_query.next().await?.unwrap().get::<i64>(0)?;
            let sql = format!("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < ?1) SELECT SUM(json_extract(d.j, '{}' )) FROM d, seq", target);
            let start = Instant::now();
            let mut q = conn.query(&sql, [reps]).await?;
            let row = q.next().await?.expect("one aggregate row");
            let result = row.get::<i64>(0)?;
            let elapsed = start.elapsed().as_secs_f64();
            println!("{{\"engine\":\"turso-json-extract\",\"storage\":\"{kind}\",\"n\":{n},\"repetitions\":{reps},\"target\":\"last\",\"total_ms\":{:.6},\"per_lookup_us\":{:.6},\"sum\":{result},\"json_bytes\":{},\"stored_bytes\":{stored_bytes}}}", elapsed*1000.0, elapsed*1e6/reps as f64, doc.len());
        }
    }
    let payload = r#"{"update_id":1001,"message":{"message_id":12,"chat":{"id":-100123,"type":"supergroup"},"from":{"id":42,"username":"synthetic_user"},"text":"hello from a synthetic benchmark"},"callback_query":{"id":"synthetic-callback","data":"button:confirm"}}"#;
    for (kind, insert) in [("text", "INSERT INTO d VALUES(?1)"), ("jsonb", "INSERT INTO d VALUES(jsonb(?1))")] {
        conn.execute("DELETE FROM d", ()).await?;
        conn.execute(insert, [payload]).await?;
        let mut size_query = conn.query("SELECT length(j) FROM d", ()).await?;
        let stored_bytes = size_query.next().await?.unwrap().get::<i64>(0)?;
        let reps = 10_000i64;
        let sql = "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < ?1) SELECT SUM(json_extract(d.j,'$.update_id') + json_extract(d.j,'$.message.chat.id') + length(json_extract(d.j,'$.message.from.username')) + length(json_extract(d.j,'$.message.text')) + length(json_extract(d.j,'$.callback_query.data'))) FROM d, seq";
        let start = Instant::now();
        let mut q = conn.query(sql, [reps]).await?;
        let row = q.next().await?.expect("one aggregate row");
        let result = row.get::<i64>(0)?;
        let elapsed = start.elapsed().as_secs_f64();
        println!("{{\"engine\":\"turso-json-extract\",\"storage\":\"{kind}\",\"workload\":\"synthetic-telegram-multipath\",\"repetitions\":{reps},\"total_ms\":{:.6},\"per_document_us\":{:.6},\"sum\":{result},\"json_bytes\":{},\"stored_bytes\":{stored_bytes}}}", elapsed*1000.0,elapsed*1e6/reps as f64,payload.len());
    }
    Ok(())
}
