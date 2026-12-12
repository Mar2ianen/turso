#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{
    black_box, criterion_group, criterion_main, Criterion, Throughput,
};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};

use turso_core::vector::dense_prefix_cache::{
    CacheIdentity, DensePrefixCache, PrefixCacheSnapshot, StagedRow,
};
use turso_core::vector::matryoshka::prefix_cosine_f32;
use turso_core::vector::vector_types::Vector;

fn pseudo_random_unit(n: usize, seed: u64) -> Vec<f32> {
    let mut state = seed;
    let mut v: Vec<f32> = (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        })
        .collect();
    let norm = v
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    v.iter_mut().for_each(|x| *x = (*x as f64 / norm) as f32);
    v
}

#[turso_macros::codspeed_criterion_benchmark]
fn bench_dense_prefix_cache(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("dense_prefix_cache");
    let dims = 512usize;
    let rows = 4096usize;
    let prefix = 128usize;
    let corpus: Vec<f32> = (0..rows)
        .flat_map(|i| pseudo_random_unit(dims, 1000 + i as u64))
        .collect();
    let query = pseudo_random_unit(dims, 77);

    let cache = DensePrefixCache::new(64 * 1024 * 1024);
    let staged_rows: Vec<StagedRow<'_>> = (0..rows)
        .map(|i| StagedRow {
            rowid: i as i64,
            prefix: &corpus[i * dims..i * dims + prefix],
            total_norm: 1.0,
        })
        .collect();
    let staged = cache.stage(prefix, &staged_rows).unwrap();
    let token = cache.publish(
        staged,
        PrefixCacheSnapshot::Mvcc { begin_ts: 1 },
        CacheIdentity {
            database_incarnation: 1,
            index_runtime_id: 1,
            schema_generation: 1,
        },
    );
    let segments = cache.segments_for_token(&token);
    assert_eq!(segments.len(), 1);

    // Record-decode proxy blobs: f32 row bytes + Float32Dense type byte (1).
    let blobs: Vec<Vec<u8>> = (0..rows)
        .map(|i| {
            let mut b: Vec<u8> = corpus[i * dims..(i + 1) * dims]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            b.push(1);
            b
        })
        .collect();

    group.throughput(Throughput::Elements((rows * prefix) as u64));
    group.bench_function(format!("cache_prefix_scan/{rows}x{prefix}"), |b| {
        b.iter(|| {
            let mut acc = 0.0f64;
            for segment in &segments {
                for rowid in 0..rows as i64 {
                    let (p, _, _) = segment.get(rowid).unwrap();
                    acc += prefix_cosine_f32(&query[..prefix], p);
                }
            }
            black_box(acc)
        })
    });
    // Proxy for the toy-IVF ReadCandidate path minus the B-tree seek:
    // owned-copy parse per row, then prefix cosine.
    group.bench_function(format!("record_decode_proxy/{rows}x{prefix}"), |b| {
        b.iter(|| {
            let mut acc = 0.0f64;
            for blob in &blobs {
                let vector = Vector::from_slice_owned(blob).unwrap();
                acc += prefix_cosine_f32(&query[..prefix], &vector.as_f32_slice()[..prefix]);
            }
            black_box(acc)
        })
    });
    group.finish();
}

criterion_group!(benches, bench_dense_prefix_cache);
criterion_main!(benches);
