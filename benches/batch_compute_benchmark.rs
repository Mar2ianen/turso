#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{
    black_box, criterion_group, criterion_main, Criterion, Throughput,
};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};

use turso_core::batch_compute::{
    count_gt, distance_batch, filter_rows_gt, filter_values_gt, kernels, project_rows, reduce_sum,
    top_k_smallest, DistanceKind, F32Batch,
};
use turso_core::vector::operations::distance_cos::vector_distance_cos;
use turso_core::vector::vector_types::Vector;

fn pseudo_random_f32(n: usize, seed: u64) -> Vec<f32> {
    let mut state = seed;
    (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        })
        .collect()
}

#[turso_macros::codspeed_criterion_benchmark]
fn bench_batch_compute(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("batch_compute");
    for (rows, dims) in [
        (16usize, 8usize),
        (256, 8),
        (4096, 8),
        (256, 384),
        (4096, 384),
    ] {
        let data = pseudo_random_f32(rows * dims, 42 + dims as u64);
        let query = pseudo_random_f32(dims, 1000 + dims as u64);
        let batch = F32Batch::new(&data, dims).unwrap();
        let mut out = vec![0.0f32; rows];
        let row_vectors: Vec<Vector> = (0..rows)
            .map(|i| Vector::from_f32(batch.row(i).to_vec()))
            .collect();
        let query_vector = Vector::from_f32(query.clone());
        let indices = filter_rows_gt(batch, 0, 0.5);

        group.throughput(Throughput::Elements((rows * dims) as u64));
        group.bench_function(format!("filter/{rows}x{dims}"), |b| {
            b.iter(|| black_box(filter_values_gt(&data, 0.5)))
        });
        group.bench_function(format!("project/{rows}x{dims}"), |b| {
            b.iter(|| black_box(project_rows(batch, &indices)))
        });
        group.bench_function(format!("sum/{rows}x{dims}"), |b| {
            b.iter(|| black_box(reduce_sum(&data)))
        });
        group.bench_function(format!("sum_scalar/{rows}x{dims}"), |b| {
            b.iter(|| black_box(kernels::sum_scalar(&data)))
        });
        group.bench_function(format!("count_gt/{rows}x{dims}"), |b| {
            b.iter(|| black_box(count_gt(&data, 0.5)))
        });
        group.bench_function(format!("distance_batch_cos/{rows}x{dims}"), |b| {
            b.iter(|| {
                distance_batch(&query, batch, DistanceKind::Cosine, &mut out).unwrap();
                black_box(out[0])
            })
        });
        // Per-row proxy: the existing public per-pair API, one call per
        // row. This is not a measured VDBE scan; slice 1 claims only
        // kernel-level comparisons.
        group.bench_function(format!("distance_per_row_cos/{rows}x{dims}"), |b| {
            b.iter(|| {
                for (i, row_vector) in row_vectors.iter().enumerate() {
                    out[i] = vector_distance_cos(&query_vector, row_vector).unwrap() as f32;
                }
                black_box(out[0])
            })
        });
        group.bench_function(format!("top_k/{rows}x{dims}"), |b| {
            b.iter(|| black_box(top_k_smallest(&out, 10)))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_batch_compute);
criterion_main!(benches);
