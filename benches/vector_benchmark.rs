#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{
    black_box, criterion_group, criterion_main, Criterion, Throughput,
};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};

use turso_core::vector::operations::{
    distance_cos::vector_distance_cos, distance_dot::vector_distance_dot,
    distance_l2::vector_distance_l2,
};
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
fn bench_vector_distances(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("vector_distance");
    for dims in [8usize, 32, 384, 512, 1536] {
        let a_f32 = pseudo_random_f32(dims, 42 + dims as u64);
        let b_f32 = pseudo_random_f32(dims, 1000 + dims as u64);
        let va_dense = Vector::from_f32(a_f32.clone());
        let vb_dense = Vector::from_f32(b_f32.clone());
        // Quantized Float8 views of the same data (alpha/shift from range).
        let quantize = |values: &[f32]| {
            let min = values.iter().cloned().fold(f32::INFINITY, f32::min);
            let max = values.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            let alpha = if max > min { (max - min) / 255.0 } else { 1.0 };
            let shift = min;
            let q: Vec<u8> = values
                .iter()
                .map(|x| (((x - shift) / alpha).round().clamp(0.0, 255.0)) as u8)
                .collect();
            (q, alpha, shift)
        };
        let (qa, alpha_a, shift_a) = quantize(&a_f32);
        let (qb, alpha_b, shift_b) = quantize(&b_f32);
        let va_f8 = Vector::from_f8(dims, qa.into(), alpha_a, shift_a).unwrap();
        let vb_f8 = Vector::from_f8(dims, qb.into(), alpha_b, shift_b).unwrap();

        group.throughput(Throughput::Elements(dims as u64));
        group.bench_function(format!("f32_cos/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_cos(&va_dense, &vb_dense).unwrap()))
        });
        group.bench_function(format!("f32_dot/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_dot(&va_dense, &vb_dense).unwrap()))
        });
        group.bench_function(format!("f32_l2/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_l2(&va_dense, &vb_dense).unwrap()))
        });
        group.bench_function(format!("f8_cos/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_cos(&va_f8, &vb_f8).unwrap()))
        });
        group.bench_function(format!("f8_dot/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_dot(&va_f8, &vb_f8).unwrap()))
        });
        group.bench_function(format!("f8_l2/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_l2(&va_f8, &vb_f8).unwrap()))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_vector_distances);
criterion_main!(benches);
