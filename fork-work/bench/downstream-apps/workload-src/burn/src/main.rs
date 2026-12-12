//! T23 deterministic Burn dataset workload over the Turso-backed
//! SqliteDataset: write N items, publish (commit + WAL checkpoint),
//! then random-access get_many. Output checksum must match across arms.
use burn_dataset::{Dataset, SqliteDataset, SqliteDatasetWriter};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Item {
    column_str: String,
    column_bytes: Vec<u8>,
    column_int: i64,
    column_bool: bool,
    column_float: f64,
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn main() {
    let rows: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20000);
    let db_path = std::env::var("BENCH_DB").expect("BENCH_DB set");
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_path}-wal"));
    let _ = std::fs::remove_file(format!("{db_path}-shm"));
    let _ = std::fs::remove_file(format!("{db_path}.tmp"));

    let mut rng = Lcg(4242);
    let mut writer = SqliteDatasetWriter::<Item>::new(std::path::Path::new(&db_path), true)
        .expect("writer");
    for i in 0..rows {
        let item = Item {
            column_str: format!("item-{i}-{}", rng.next() % 100000),
            column_bytes: (0..32).map(|_| (rng.next() % 256) as u8).collect(),
            column_int: i as i64,
            column_bool: i % 2 == 0,
            column_float: (rng.next() % 10000) as f64 / 100.0,
        };
        writer.write("train", &item).expect("write");
    }
    writer.set_completed().expect("set_completed");
    drop(writer);

    let dataset = SqliteDataset::<Item>::from_db_file(std::path::Path::new(&db_path), "train")
        .expect("open dataset");
    let len = dataset.len();
    let mut checksum: i64 = 0;
    let mut indexes: Vec<usize> = (0..5000).map(|_| (rng.next() as usize) % rows.max(1)).collect();
    indexes.extend(0..rows.min(100));
    let fetched = dataset.get_many(indexes).expect("get_many");
    for item in &fetched {
        checksum = checksum
            .wrapping_add(item.column_int)
            .wrapping_mul(31)
            .wrapping_add(item.column_str.len() as i64);
    }
    println!("{{\"rows\":{rows},\"len\":{len},\"checksum\":{checksum}}}");
}
