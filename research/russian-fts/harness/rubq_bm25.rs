use anyhow::{Context, Result, bail};
use csv::ReaderBuilder;
use serde_json::json;
use std::{collections::HashMap, env, fs, io::Read, path::{Path, PathBuf}, time::{Instant, SystemTime, UNIX_EPOCH}};
use tantivy::{collector::TopDocs, doc, query::QueryParser, schema::{IndexRecordOption, Schema, Term, TextFieldIndexing, TextOptions, Value, STORED}, tokenizer::{Language, LowerCaser, SimpleTokenizer, Stemmer, TextAnalyzer}, Index, TantivyDocument};

fn arg(args: &[String], name: &str, fallback: &str) -> String {
    args.windows(2).find(|p| p[0] == name).map(|p| p[1].clone()).unwrap_or_else(|| fallback.into())
}


fn query_terms(input: &str) -> String {
    let mut terms = Vec::<String>::new();
    let mut current = String::new();
    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    terms.into_iter().map(|term| format!("\"{}\"", term.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR ")
}

fn percentiles(values: &[f64]) -> serde_json::Value {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pct = |q: f64| sorted[((q * sorted.len() as f64).ceil() as usize).saturating_sub(1).min(sorted.len() - 1)];
    json!({"p50_ms":pct(0.50),"p90_ms":pct(0.90),"p95_ms":pct(0.95),"p99_ms":pct(0.99),"max_ms":sorted[sorted.len()-1],"n":sorted.len(),"latency_ms_raw":values})
}

fn query_metric(ranked: &[String], relevant: &HashMap<String, i32>) -> serde_json::Value {
    let positive: HashMap<&str, i32> = relevant.iter().filter(|(_, score)| **score > 0).map(|(id, score)| (id.as_str(), *score)).collect();
    let total = positive.len();
    let mut row = serde_json::Map::new();
    row.insert("relevant_count".into(), json!(total));
    for k in [10usize, 100] {
        let hits = ranked.iter().take(k).filter(|id| positive.contains_key(id.as_str().unwrap_or_default())).count();
        row.insert(format!("recall@{k}"), json!(if total == 0 { 0.0 } else { hits as f64 / total as f64 }));
        if k == 10 { row.insert("hit_rate@10".into(), json!(if hits > 0 { 1.0 } else { 0.0 })); }
    }
    for k in [10usize, 20] {
        let dcg = ranked.iter().take(k).enumerate().map(|(i,id)| {
            let gain = positive.get(id.as_str()).copied().unwrap_or(0);
            ((2_f64.powi(gain) - 1.0) / ((i + 2) as f64).log2())
        }).sum::<f64>();
        let mut ideal = positive.values().copied().collect::<Vec<_>>(); ideal.sort_unstable_by(|a,b| b.cmp(a));
        let idcg = ideal.iter().take(k).enumerate().map(|(i,g)| (2_f64.powi(*g)-1.0)/((i+2) as f64).log2()).sum::<f64>();
        row.insert(format!("ndcg@{k}"), json!(if idcg == 0.0 { 0.0 } else { dcg / idcg }));
    }
    let first = ranked.iter().take(10).position(|id| positive.contains_key(id.as_str())).map(|i| i + 1);
    row.insert("mrr@10".into(), json!(first.map(|p| 1.0 / p as f64).unwrap_or(0.0)));
    row.insert("query_without_qrels".into(), json!(total == 0));
    serde_json::Value::Object(row)
}

fn sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut input = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop { let count = input.read(&mut buffer)?; if count == 0 { break; } digest.update(&buffer[..count]); }
    Ok(format!("{:x}", digest.finalize()))
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let corpus_path = PathBuf::from(arg(&args, "--corpus", "/lab/corpus.csv"));
    let query_path = PathBuf::from(arg(&args, "--queries", "/lab/queries.csv"));
    let qrels_path = PathBuf::from(arg(&args, "--qrels", "/lab/qrels.csv"));
    let index_path = PathBuf::from(arg(&args, "--index-dir", "/lab/db/turso-harness/rubq-bm25"));
    let out_path = PathBuf::from(arg(&args, "--out", "/lab/results/rubq-bm25.jsonl"));
    let dataset = arg(&args, "--dataset", "mteb/RuBQRetrieval");
    let dataset_revision = arg(&args, "--dataset-revision", "807ad9cf7faa4a35149a8c26d9f4033547aa9a19");
    let dataset_license = arg(&args, "--dataset-license", "cc-by-sa-4.0");
    let task = arg(&args, "--task-label", "T22-public-lexical-retrieval-RuBQ");
    let split = arg(&args, "--split", "test");
    let writer_threads: usize = arg(&args, "--writer-threads", "4").parse()?;
    for path in [&corpus_path, &query_path, &qrels_path] { if !path.is_file() { bail!("input CSV not found: {}", path.display()); } }
    if index_path.exists() { bail!("index directory already exists: {}", index_path.display()); }
    fs::create_dir_all(&index_path)?;

    let mut schema_builder = Schema::builder();
    let id_field = schema_builder.add_text_field("doc_id", STORED);
    let text_opts = TextOptions::default().set_indexing_options(TextFieldIndexing::default().set_tokenizer("ru_stem").set_index_option(IndexRecordOption::WithFreqsAndPositions));
    let body_field = schema_builder.add_text_field("body", text_opts);
    let schema = schema_builder.build();
    let index = Index::create_in_dir(&index_path, schema)?;
    let analyzer = TextAnalyzer::builder(SimpleTokenizer::default()).filter(LowerCaser).filter(Stemmer::new(Language::Russian)).build();
    index.tokenizers().register("ru_stem", analyzer);

    let build_start = Instant::now();
    let mut writer = index.writer_with_num_threads(writer_threads, 256_000_000)?;
    let mut corpus_reader = ReaderBuilder::new().has_headers(true).from_path(&corpus_path)?;
    let headers = corpus_reader.headers()?.clone();
    let id_col = headers.iter().position(|h| h == "doc_id").context("doc_id column missing")?;
    let text_col = headers.iter().position(|h| h == "text").context("text column missing")?;
    let mut doc_count = 0u64;
    for (row_index, row) in corpus_reader.records().enumerate() {
        let row = row.with_context(|| format!("invalid corpus CSV row {}", row_index + 2))?;
        writer.add_document(doc!(id_field => row.get(id_col).unwrap_or_default().to_owned(), body_field => row.get(text_col).unwrap_or_default().to_owned()))?;
        doc_count += 1;
    }
    writer.commit()?;
    drop(writer);
    let indexing_ms = build_start.elapsed().as_secs_f64() * 1000.0;
    let index_bytes = fs::read_dir(&index_path)?.try_fold(0u64, |sum, entry| -> Result<u64> { let p=entry?.path(); Ok(sum + if p.is_file(){fs::metadata(p)?.len()}else{0}) })?;

    let qrels = {
        let mut reader = ReaderBuilder::new().has_headers(true).from_path(&qrels_path)?;
        let h = reader.headers()?.clone();
        let q = h.iter().position(|x| x == "query_id").context("query_id column missing in qrels")?;
        let d = h.iter().position(|x| x == "doc_id").context("doc_id column missing in qrels")?;
        let s = h.iter().position(|x| x == "score").context("score column missing in qrels")?;
        let mut map: HashMap<String, HashMap<String, i32>> = HashMap::new();
        for row in reader.records() { let row=row?; map.entry(row[q].to_owned()).or_default().insert(row[d].to_owned(), row[s].parse()?); }
        map
    };

    let reader = index.reader()?;
    let searcher = reader.searcher();
    let query_parser = QueryParser::for_index(&index, vec![body_field]);
    let mut query_reader = ReaderBuilder::new().has_headers(true).from_path(&query_path)?;
    let qheaders = query_reader.headers()?.clone();
    let qid_col = qheaders.iter().position(|h| h == "query_id").context("query_id column missing")?;
    let query_col = qheaders.iter().position(|h| h == "text").context("text column missing")?;
    let mut latencies = Vec::new();
    let mut per_query = Vec::new();
    let search_start = Instant::now();
    for (query_index, row) in query_reader.records().enumerate() {
        let row = row.with_context(|| format!("invalid query CSV row {}", query_index + 2))?;
        let qid = row[qid_col].to_owned();
        let query_text = row[query_col].to_owned();
        let tick = Instant::now();
        let query = query_parser.parse_query(&query_terms(&query_text))?;
        let hits = searcher.search(&query, &TopDocs::with_limit(100).order_by_score())?;
        let mut ids = Vec::with_capacity(hits.len());
        let mut scores = Vec::with_capacity(hits.len());
        for (score, address) in hits { let doc: TantivyDocument = searcher.doc(address)?; ids.push(doc.get_first(id_field).and_then(|v| v.as_str()).context("stored document id missing")?.to_owned()); scores.push(score as f64); }
        let elapsed_ms = tick.elapsed().as_secs_f64() * 1000.0;
        latencies.push(elapsed_ms);
        let empty_qrels = HashMap::new();
        let metric = query_metric(&ids, qrels.get(&qid).unwrap_or(&empty_qrels));
        per_query.push(json!({"query_id":qid,"retrieval_latency_ms":elapsed_ms,"query_length_words":query_text.split_whitespace().count(),"top100_count":ids.len(),"top100_doc_ids":ids,"top100_scores":scores,"metrics":metric}));
    }
    let search_wall_ms = search_start.elapsed().as_secs_f64() * 1000.0;
    let values = per_query.iter().map(|r| r["metrics"].clone()).collect::<Vec<_>>();
    let metric_names = ["ndcg@10","ndcg@20","mrr@10","recall@10","recall@100","hit_rate@10"];
    let aggregate = |name: &str, rows: &[serde_json::Value], only_qrels: bool| -> f64 {
        let selected = rows.iter().filter(|r| !only_qrels || !r["query_without_qrels"].as_bool().unwrap_or(true)).collect::<Vec<_>>();
        if selected.is_empty() { return 0.0; }
        selected.iter().map(|r| r[name].as_f64().unwrap_or(0.0)).sum::<f64>() / selected.len() as f64
    };
    let metrics_all = metric_names.iter().map(|n| ((*n).to_owned(), json!(aggregate(n,&values,false)))).collect::<serde_json::Map<_,_>>();
    let metrics_with_qrels = metric_names.iter().map(|n| ((*n).to_owned(), json!(aggregate(n,&values,true)))).collect::<serde_json::Map<_,_>>();
    let no_qrels = values.iter().filter(|r| r["query_without_qrels"].as_bool().unwrap_or(false)).count();
    let output = json!({
        "schema_version":1,"task":task,"engine":"standalone_tantivy_bm25",
        "dataset":dataset,"dataset_revision":dataset_revision,"dataset_license":dataset_license,"split":split,
        "dataset_files":{"corpus":{"sha256":sha256(&corpus_path)?},"queries":{"sha256":sha256(&query_path)?},"qrels":{"sha256":sha256(&qrels_path)?}},
        "analyzer":{"tokenizer":"Tantivy 0.26.2 SimpleTokenizer -> LowerCaser -> Stemmer(Russian)","same_as_turso_ru_stem":true},
        "indexing":{"documents":doc_count,"wall_ms":indexing_ms,"documents_per_second":doc_count as f64/(indexing_ms/1000.0),"index_bytes":index_bytes,"writer_threads":writer_threads,"writer_memory_budget_bytes":256_000_000},
        "quality_metrics_all_queries_macro":metrics_all,"quality_metrics_queries_with_qrels_macro":metrics_with_qrels,
        "query_counts":{"queries":per_query.len(),"queries_with_relevant_qrels":per_query.len()-no_qrels,"queries_without_relevant_qrels":no_qrels},
        "retrieval":{"type":"BM25","top_k":100,"latency_ms":percentiles(&latencies),"query_wall_ms":search_wall_ms,"per_query_results":per_query},
        "safety_scope":"public labeled dataset only; raw document/query text excluded from outputs","raw_text_published":false,
        "timestamp_unix_ms":SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis()
    });
    if let Some(parent)=out_path.parent(){fs::create_dir_all(parent)?;}
    use std::io::Write;
    let mut out=fs::OpenOptions::new().create(true).append(true).open(out_path)?;
    writeln!(out,"{}",output)?;
    println!("{}",output);
    Ok(())
}
