use jsonb_layout_probes::{compact, Document, Layout, PathItem};
use serde_json::{Map, Value};
use std::{hint::black_box, time::Instant};

fn percentile(mut values: Vec<f64>, q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values[((values.len() as f64 * q).ceil() as usize)
        .saturating_sub(1)
        .min(values.len() - 1)]
}

fn main() {
    for count in [65_536usize, 1_000_000] {
        let mut map = Map::new();
        for index in 0..count {
            map.insert(format!("k{index:08}"), Value::from(index as u64));
        }
        let value = Value::Object(map);
        let key = format!("k{:08}", count - 1);

        let start = Instant::now();
        let mut old = Document::encode(&value, Layout::SortedDirectory).expect("old sorted encode");
        let old_encode_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let old_value = old
            .lookup(black_box(&[PathItem::Key(&key)]))
            .expect("old lookup")
            .expect("key exists");
        let old_cold_us = start.elapsed().as_secs_f64() * 1e6;
        black_box(old_value);
        let mut old_warm = Vec::with_capacity(2_000);
        for _ in 0..2_000 {
            let start = Instant::now();
            black_box(
                old.lookup(black_box(&[PathItem::Key(&key)]))
                    .expect("old warm lookup"),
            );
            old_warm.push(start.elapsed().as_secs_f64() * 1e6);
        }

        let start = Instant::now();
        let compact = compact::Document::encode(&value).expect("compact encode and validate");
        let compact_encode_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        let compact_value = compact
            .lookup(black_box(&[compact::PathItem::Key(&key)]))
            .expect("key exists");
        let compact_cold_us = start.elapsed().as_secs_f64() * 1e6;
        black_box(compact_value);
        let mut compact_warm = Vec::with_capacity(2_000);
        for _ in 0..2_000 {
            let start = Instant::now();
            black_box(
                compact
                    .lookup(black_box(&[compact::PathItem::Key(&key)]))
                    .expect("compact warm lookup"),
            );
            compact_warm.push(start.elapsed().as_secs_f64() * 1e6);
        }
        println!(
            "{{\"n\":{count},\"old_sorted_bytes\":{},\"compact_bytes\":{},\"old_bytes_per_pair\":{:.4},\"compact_bytes_per_pair\":{:.4},\"old_encode_ms\":{old_encode_ms:.3},\"compact_encode_validate_ms\":{compact_encode_ms:.3},\"old_owned_cold_lookup_us\":{old_cold_us:.4},\"compact_borrowed_cold_lookup_us\":{compact_cold_us:.4},\"old_owned_warm_p50_us\":{:.4},\"old_owned_warm_p95_us\":{:.4},\"compact_borrowed_warm_p50_us\":{:.4},\"compact_borrowed_warm_p95_us\":{:.4}}}",
            old.bytes.len(),
            compact.as_bytes().len(),
            old.bytes.len() as f64 / count as f64,
            compact.as_bytes().len() as f64 / count as f64,
            percentile(old_warm.clone(), 0.50),
            percentile(old_warm, 0.95),
            percentile(compact_warm.clone(), 0.50),
            percentile(compact_warm, 0.95),
        );
    }
}
