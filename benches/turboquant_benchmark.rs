#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{
    black_box, criterion_group, criterion_main, Criterion, Throughput,
};
#[cfg(not(feature = "codspeed"))]
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};

use turso_core::vector::operations::distance_dot::vector_distance_dot;
use turso_core::vector::turboquant::{
    QjlKind, RotationKind, TurboQuantCodec, TurboQuantConfig, TurboQuantMode,
};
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
fn bench_turboquant(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("turboquant");
    for dims in [384usize, 512] {
        let x = pseudo_random_unit(dims, 42 + dims as u64);
        let q = pseudo_random_unit(dims, 1000 + dims as u64);
        for bits in [2u8, 3, 4] {
            let codec = TurboQuantCodec::new(
                dims,
                TurboQuantConfig {
                    bits,
                    mode: TurboQuantMode::InnerProduct,
                    seed: 7,
                    rotation: RotationKind::Hadamard,
                    // Legacy FastTQ estimator, as originally benched.
                    qjl: QjlKind::Orthogonal,
                },
            )
            .unwrap();
            let code = codec.encode(&x).unwrap();
            let mut out = vec![0.0f32; dims];
            group.throughput(Throughput::Elements(dims as u64));
            group.bench_function(format!("encode_ip{bits}/{dims}"), |b| {
                b.iter(|| black_box(codec.encode(&x).unwrap().mse_packed.len()))
            });
            group.bench_function(format!("decode_ip{bits}/{dims}"), |b| {
                b.iter(|| {
                    codec.decode_mse(&code, &mut out).unwrap();
                    black_box(out[0])
                })
            });
            group.bench_function(format!("estimate_ip{bits}/{dims}"), |b| {
                b.iter(|| black_box(codec.estimate_dot(&code, &q).unwrap()))
            });
        }
        let vx = Vector::from_f32(x.clone());
        let vq = Vector::from_f32(q.clone());
        group.bench_function(format!("f32_dot/{dims}"), |b| {
            b.iter(|| black_box(vector_distance_dot(&vx, &vq).unwrap()))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_turboquant);
criterion_main!(benches);
