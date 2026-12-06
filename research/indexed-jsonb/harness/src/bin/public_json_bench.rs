use anyhow::{bail, Context, Result};
use std::{env, fs, path::Path, time::Instant};
use turso::Builder;

#[tokio::main]
async fn main() -> Result<()> {
    let paths: Vec<_> = env::args().skip(1).collect();
    if paths.is_empty() { bail!("pass one or more JSON corpus paths"); }
    let db = Builder::new_local(":memory:").build().await?;
    let conn = db.connect()?;
    conn.execute("CREATE TABLE d(j)", ()).await?;
    for file in paths {
        let name = Path::new(&file).file_name().and_then(|x| x.to_str()).unwrap_or("unknown");
        let path = match name {
            "canada.json" => "$.features[0].properties.name",
            "citm_catalog.json" => "$.performances[0].eventId",
            _ => bail!("no deterministic path registered for {name}"),
        };
        let doc = fs::read_to_string(&file).with_context(|| format!("read {file}"))?;
        for (kind, insert) in [("text", "INSERT INTO d VALUES(?1)"), ("jsonb", "INSERT INTO d VALUES(jsonb(?1))")] {
            conn.execute("DELETE FROM d", ()).await?;
            let build_start = Instant::now();
            conn.execute(insert, [doc.as_str()]).await?;
            let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
            let mut size_query = conn.query("SELECT length(CAST(j AS BLOB)) FROM d", ()).await?;
            let stored_bytes = size_query.next().await?.unwrap().get::<i64>(0)?;
            for run in 0..5 {
                let repetitions = 20;
                let sql = format!("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < {repetitions}) SELECT SUM(length(json_extract(d.j, ?1))) FROM d, seq");
                let started = Instant::now();
                let mut query = conn.query(&sql, [path]).await?;
                let row = query.next().await?.unwrap();
                let sum = row.get::<i64>(0)?;
                let elapsed = started.elapsed().as_secs_f64();
                println!("{{\"engine\":\"turso\",\"corpus\":\"{name}\",\"storage\":\"{kind}\",\"run\":{run},\"repetitions\":{repetitions},\"path\":\"{path}\",\"build_ms\":{build_ms:.6},\"query_ms\":{:.6},\"per_lookup_us\":{:.6},\"input_bytes\":{},\"stored_bytes\":{stored_bytes},\"sum\":{sum}}}", elapsed*1000.0,elapsed*1e6/repetitions as f64,doc.len());
            }
        }
    }
    Ok(())
}
