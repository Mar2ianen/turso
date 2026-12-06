use jsonb_layout_probes::{compact, relative};
use serde_json::{Map, Value};
use std::{hint::black_box, time::Instant};

fn main() {
    for count in [65_536usize, 1_000_000] {
        let mut map = Map::new();
        for index in 0..count {
            map.insert(format!("k{index:08}"), Value::from(index as u64));
        }
        let value = Value::Object(map);
        let key = format!("k{:08}", count - 1);

        let start = Instant::now();
        let absolute = compact::Document::encode(&value).expect("absolute encode and validate");
        let absolute_encode_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        black_box(absolute.lookup(black_box(&[compact::PathItem::Key(&key)])));
        let absolute_lookup_us = start.elapsed().as_secs_f64() * 1e6;

        let start = Instant::now();
        let relative = relative::Document::encode(&value).expect("relative encode and validate");
        let relative_encode_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        black_box(relative.lookup(black_box(&[relative::PathItem::Key(&key)])));
        let relative_lookup_us = start.elapsed().as_secs_f64() * 1e6;

        println!(
            "{{\"n\":{count},\"absolute_bytes\":{},\"relative_bytes\":{},\"absolute_encode_validate_ms\":{absolute_encode_ms:.3},\"relative_encode_validate_ms\":{relative_encode_ms:.3},\"absolute_cold_lookup_us\":{absolute_lookup_us:.4},\"relative_cold_lookup_us\":{relative_lookup_us:.4}}}",
            absolute.as_bytes().len(), relative.as_bytes().len()
        );
    }
}
