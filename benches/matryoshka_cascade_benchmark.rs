#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{
    black_box, criterion_group, criterion_main, Criterion, Throughput,
};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};

use turso_core::vector::matryoshka::{cascade_topk_dot, prefix_cosine_f32, CascadeMode};
use turso_core::vector::operations::distance_cos::vector_distance_cos;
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
fn bench_matryoshka(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("matryoshka");
    let dims = 512usize;
    let rows = 4096usize;
    let mut corpus = Vec::with_capacity(rows * dims);
    let mut norms = Vec::with_capacity(rows);
    for i in 0..rows {
        let v = pseudo_random_unit(dims, 1000 + i as u64);
        norms.push(1.0f32);
        corpus.extend_from_slice(&v);
    }
    let query = pseudo_random_unit(dims, 77);
    let query_vector = Vector::from_f32(query.clone());
    let first_row = Vector::from_f32(corpus[..dims].to_vec());

    for prefix in [128usize, 256, 512] {
        group.throughput(Throughput::Elements(prefix as u64));
        group.bench_function(format!("prefix_cos_f32/{prefix}"), |b| {
            b.iter(|| black_box(prefix_cosine_f32(&query[..prefix], &corpus[..prefix])))
        });
    }
    group.bench_function("full_cos_f32/512", |b| {
        b.iter(|| black_box(vector_distance_cos(&query_vector, &first_row).unwrap()))
    });
    for (name, mode) in [
        ("cascade_bounded128", CascadeMode::ExactBounded),
        ("cascade_approx128_cand100", CascadeMode::ApproxTopN(100)),
    ] {
        group.throughput(Throughput::Elements((rows * dims) as u64));
        group.bench_function(format!("{name}/{rows}x{dims}"), |b| {
            b.iter(|| {
                black_box(
                    cascade_topk_dot(&corpus, dims, &norms, &query, 128, 10, mode)
                        .unwrap()
                        .0[0]
                        .1,
                )
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_matryoshka);
criterion_main!(benches);
