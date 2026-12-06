use jsonb_layout_probes::{Document, Layout, PathItem};
use serde_json::{Map, Value};
use std::{hint::black_box, time::Instant};

fn percentile(mut x: Vec<f64>, q: f64) -> f64 {
    x.sort_by(f64::total_cmp);
    x[((x.len() as f64 * q).ceil() as usize)
        .saturating_sub(1)
        .min(x.len() - 1)]
}
fn main() {
    let layouts = [
        ("sorted", Layout::SortedDirectory),
        ("hash", Layout::HashDirectory),
        ("adaptive", Layout::Adaptive),
        ("lazy_side", Layout::LazySideIndex),
    ];
    for n in [4usize, 16, 128, 4096, 65536, 1_000_000] {
        let mut map = Map::new();
        for i in 0..n {
            map.insert(format!("k{i:08}"), Value::from(i as u64));
        }
        let value = Value::Object(map);
        for (name, layout) in layouts {
            let start = Instant::now();
            let mut doc = Document::encode(&value, layout).expect("encode");
            let build_ms = start.elapsed().as_secs_f64() * 1000.0;
            let key = format!("k{:08}", n - 1);
            let t = Instant::now();
            black_box(doc.lookup(&[PathItem::Key(&key)]).expect("lookup"));
            let cold_hit_us = t.elapsed().as_secs_f64() * 1e6;
            let mut warm = Vec::with_capacity(1000);
            for _ in 0..1000 {
                let t = Instant::now();
                black_box(
                    doc.lookup(black_box(&[PathItem::Key(&key)]))
                        .expect("lookup"),
                );
                warm.push(t.elapsed().as_secs_f64() * 1e6);
            }
            let mut miss_doc = Document::encode(&value, layout).expect("encode miss doc");
            let t = Instant::now();
            black_box(miss_doc.lookup(&[PathItem::Key("missing")]).expect("miss"));
            let cold_miss_us = t.elapsed().as_secs_f64() * 1e6;
            let bytes = doc.bytes.len();
            println!("{{\"n\":{n},\"layout\":\"{name}\",\"build_ms\":{build_ms:.6},\"bytes\":{bytes},\"bytes_per_pair\":{:.4},\"cold_hit_us\":{cold_hit_us:.4},\"cold_miss_us\":{cold_miss_us:.4},\"warm_hit_p50_us\":{:.4},\"warm_hit_p95_us\":{:.4}}}", bytes as f64/n as f64, percentile(warm.clone(),0.50), percentile(warm,0.95));
        }
        let arr = Value::Array((0..n).map(|i| Value::from(i as u64)).collect());
        for (name, layout) in layouts {
            let mut doc = Document::encode(&arr, layout).expect("encode array");
            let t = Instant::now();
            black_box(doc.lookup(&[PathItem::Index(n - 1)]).expect("array lookup"));
            let cold_last_us = t.elapsed().as_secs_f64() * 1e6;
            let t = Instant::now();
            black_box(
                doc.lookup(&[PathItem::Index(n - 1)])
                    .expect("warm array lookup"),
            );
            let warm_last_us = t.elapsed().as_secs_f64() * 1e6;
            println!("{{\"n\":{n},\"layout\":\"{name}\",\"array_bytes\":{},\"array_cold_last_us\":{cold_last_us:.4},\"array_warm_last_us\":{warm_last_us:.4}}}",doc.bytes.len());
        }
    }
}
