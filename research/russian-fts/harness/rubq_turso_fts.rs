use anyhow::{bail, Context, Result};
use csv::ReaderBuilder;
use serde_json::json;
use std::{collections::HashMap, env, fs, io::Read, path::{Path, PathBuf}, time::{Instant, SystemTime, UNIX_EPOCH}};
use turso::Builder;

fn arg(args: &[String], name: &str, fallback: &str) -> String {
    args.windows(2).find(|p| p[0] == name).map(|p| p[1].clone()).unwrap_or_else(|| fallback.into())
}
fn sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut input = fs::File::open(path)?; let mut digest = Sha256::new(); let mut buffer = [0u8; 1024 * 1024];
    loop { let n = input.read(&mut buffer)?; if n == 0 { break; } digest.update(&buffer[..n]); }
    Ok(format!("{:x}", digest.finalize()))
}
fn percentiles(values: &[f64]) -> serde_json::Value {
    let mut sorted = values.to_vec(); sorted.sort_by(f64::total_cmp);
    let pct = |q: f64| sorted[((q * sorted.len() as f64).ceil() as usize).saturating_sub(1).min(sorted.len()-1)];
    json!({"p50_ms":pct(0.50),"p90_ms":pct(0.90),"p95_ms":pct(0.95),"p99_ms":pct(0.99),"max_ms":sorted[sorted.len()-1],"n":sorted.len(),"latency_ms_raw":values})
}
fn query_terms(input: &str) -> String {
    let mut terms = Vec::<String>::new(); let mut current = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' { current.push(ch); }
        else if !current.is_empty() { terms.push(std::mem::take(&mut current)); }
    }
    if !current.is_empty() { terms.push(current); }
    terms.into_iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR ")
}
fn query_metric(ranked: &[String], relevant: &HashMap<String, i32>) -> serde_json::Value {
    let positive: HashMap<&str, i32> = relevant.iter().filter(|(_, s)| **s > 0).map(|(id,s)| (id.as_str(),*s)).collect();
    let total = positive.len(); let mut out = serde_json::Map::new(); out.insert("relevant_count".into(), json!(total));
    for k in [10usize,100] { let hits=ranked.iter().take(k).filter(|id|positive.contains_key(id.as_str())).count(); out.insert(format!("recall@{k}"),json!(if total==0 {0.0}else{hits as f64/total as f64})); if k==10 {out.insert("hit_rate@10".into(),json!(if hits>0 {1.0}else{0.0}));} }
    for k in [10usize,20] { let dcg=ranked.iter().take(k).enumerate().map(|(i,id)|(2_f64.powi(positive.get(id.as_str()).copied().unwrap_or(0))-1.0)/((i+2) as f64).log2()).sum::<f64>(); let mut ideal=positive.values().copied().collect::<Vec<_>>(); ideal.sort_unstable_by(|a,b|b.cmp(a)); let idcg=ideal.iter().take(k).enumerate().map(|(i,g)|(2_f64.powi(*g)-1.0)/((i+2) as f64).log2()).sum::<f64>(); out.insert(format!("ndcg@{k}"),json!(if idcg==0.0 {0.0}else{dcg/idcg})); }
    let first=ranked.iter().take(10).position(|id|positive.contains_key(id.as_str())).map(|i|i+1); out.insert("mrr@10".into(),json!(first.map(|p|1.0/p as f64).unwrap_or(0.0))); out.insert("query_without_qrels".into(),json!(total==0)); serde_json::Value::Object(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let corpus=PathBuf::from(arg(&args,"--corpus","/lab/rubq/corpus.csv")); let queries=PathBuf::from(arg(&args,"--queries","/lab/rubq/queries.csv")); let qrels_path=PathBuf::from(arg(&args,"--qrels","/lab/rubq/qrels.csv"));
    let db_path=PathBuf::from(arg(&args,"--db","/lab/db/turso-harness/rubq-turso-fts.db")); let out_path=PathBuf::from(arg(&args,"--out","/lab/results/turso-rubq-fts.jsonl"));
    for p in [&corpus,&queries,&qrels_path] { if !p.is_file(){bail!("input CSV not found: {}",p.display());} }
    if db_path.exists(){fs::remove_file(&db_path).with_context(||format!("remove stale scratch database {}",db_path.display()))?;} if let Some(p)=db_path.parent(){fs::create_dir_all(p)?;}
    let db=Builder::new_local(db_path.to_str().context("database path is not UTF-8")?).experimental_index_method(true).experimental_vacuum(true).build().await?; let conn=db.connect()?;
    conn.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; CREATE TABLE rubq_docs(doc_id TEXT PRIMARY KEY, body TEXT NOT NULL);").await?;
    let build_start=Instant::now(); conn.execute("BEGIN IMMEDIATE",()).await?;
    let mut reader=ReaderBuilder::new().has_headers(true).from_path(&corpus)?; let h=reader.headers()?.clone(); let id_col=h.iter().position(|x|x=="doc_id").context("doc_id column missing")?; let text_col=h.iter().position(|x|x=="text").context("text column missing")?; let mut count=0u64;
    for (i,row) in reader.records().enumerate(){let row=row.with_context(||format!("invalid corpus CSV row {}",i+2))?; conn.execute("INSERT INTO rubq_docs(doc_id,body) VALUES(?1,?2)",[row.get(id_col).unwrap_or_default(),row.get(text_col).unwrap_or_default()]).await?; count+=1;}
    conn.execute("COMMIT",()).await?;
    conn.execute("CREATE INDEX rubq_docs_ru_stem_fts ON rubq_docs USING fts (body) WITH (tokenizer = 'ru_stem')",()).await.context("create ru_stem FTS index")?;
    conn.execute("VACUUM",()).await.context("vacuum after index build")?;
    let indexing_ms=build_start.elapsed().as_secs_f64()*1000.0; let page_count={let mut q=conn.query("PRAGMA page_count",()).await?;q.next().await?.context("page_count missing")?.get::<i64>(0)?}; let page_size={let mut q=conn.query("PRAGMA page_size",()).await?;q.next().await?.context("page_size missing")?.get::<i64>(0)?}; let db_bytes=fs::metadata(&db_path)?.len();
    let mut qrels=HashMap::<String,HashMap<String,i32>>::new(); let mut qr=ReaderBuilder::new().has_headers(true).from_path(&qrels_path)?; let qh=qr.headers()?.clone(); let qc=qh.iter().position(|x|x=="query_id").context("qrels query_id missing")?; let dc=qh.iter().position(|x|x=="doc_id").context("qrels doc_id missing")?; let sc=qh.iter().position(|x|x=="score").context("qrels score missing")?;
    for row in qr.records(){let row=row?;qrels.entry(row[qc].to_owned()).or_default().insert(row[dc].to_owned(),row[sc].parse()?);}
    let mut query_reader=ReaderBuilder::new().has_headers(true).from_path(&queries)?;let qh=query_reader.headers()?.clone();let qid_col=qh.iter().position(|x|x=="query_id").context("query_id column missing")?;let query_col=qh.iter().position(|x|x=="text").context("query text column missing")?;
    let mut per_query=Vec::new();let mut latencies=Vec::new();let search_start=Instant::now();
    for row in query_reader.records(){let row=row?;let qid=row[qid_col].to_owned();let text=row[query_col].to_owned();let fts_query=query_terms(&text);let tick=Instant::now();let mut rows=conn.query("SELECT doc_id, fts_score(body, ?1) AS score FROM rubq_docs WHERE fts_match(body, ?1) ORDER BY score DESC LIMIT 100",[fts_query]).await?;let mut ranked=Vec::new();let mut ranked_scores=Vec::new();while let Some(r)=rows.next().await?{ranked.push(r.get::<String>(0)?);ranked_scores.push(r.get::<f64>(1)?);}let ms=tick.elapsed().as_secs_f64()*1000.0;latencies.push(ms);let empty=HashMap::new();let metric=query_metric(&ranked,qrels.get(&qid).unwrap_or(&empty));per_query.push(json!({"query_id":qid,"retrieval_latency_ms":ms,"query_length_words":text.split_whitespace().count(),"top100_count":ranked.len(),"top100_doc_ids":ranked,"top100_scores":ranked_scores,"metrics":metric}));}
    let search_wall_ms=search_start.elapsed().as_secs_f64()*1000.0;let names=["ndcg@10","ndcg@20","mrr@10","recall@10","recall@100","hit_rate@10"];let metrics=names.into_iter().map(|n|(n.to_owned(),json!(per_query.iter().map(|r|r["metrics"][n].as_f64().unwrap_or(0.0)).sum::<f64>()/per_query.len() as f64))).collect::<serde_json::Map<_,_>>();
    let result=json!({"schema_version":1,"task":"T09-public-search-baseline-RuBQ","engine":"turso_fts_ru_stem_bm25","dataset":"mteb/RuBQRetrieval","dataset_revision":"807ad9cf7faa4a35149a8c26d9f4033547aa9a19","dataset_license":"cc-by-sa-4.0","split":"test","dataset_files":{"corpus":{"sha256":sha256(&corpus)?},"queries":{"sha256":sha256(&queries)?},"qrels":{"sha256":sha256(&qrels_path)?}},"row_counts":{"documents":count,"queries":per_query.len(),"qrels":qrels.values().map(HashMap::len).sum::<usize>()},"analyzer":{"tokenizer":"Turso ru_stem","query_operator":"OR","ranking":"Turso fts_score (BM25), score-only Top-K"},"indexing":{"wall_ms":indexing_ms,"documents_per_second":count as f64/(indexing_ms/1000.0),"db_bytes_after_vacuum":db_bytes,"page_count":page_count,"page_size":page_size},"quality_metrics_all_queries_macro":metrics,"retrieval":{"type":"Turso FTS BM25","top_k":100,"latency_ms":percentiles(&latencies),"query_wall_ms":search_wall_ms,"per_query_results":per_query},"safety_scope":"public labeled dataset only; raw document/query text excluded from outputs","raw_text_published":false,"timestamp_unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis()});
    drop(conn);drop(db);if let Some(p)=out_path.parent(){fs::create_dir_all(p)?;}use std::io::Write;let mut file=fs::OpenOptions::new().create(true).append(true).open(out_path)?;writeln!(file,"{result}")?;file.sync_data()?;println!("{result}");Ok(())
}
