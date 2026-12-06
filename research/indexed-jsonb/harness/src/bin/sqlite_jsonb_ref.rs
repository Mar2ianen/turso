use anyhow::Result;
use std::io::{self, BufRead};
use turso::Builder;

#[tokio::main]
async fn main() -> Result<()> {
    let db = Builder::new_local(":memory:").build().await?;
    let conn = db.connect()?;
    for line in io::stdin().lock().lines() {
        let input = line?;
        let mut rows = conn.query("SELECT jsonb(?1)", [input.as_str()]).await?;
        let row = rows.next().await?.expect("jsonb returns one row");
        let bytes = row.get::<Vec<u8>>(0)?;
        println!("{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
    }
    Ok(())
}
