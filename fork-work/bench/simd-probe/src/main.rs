#![cfg_attr(feature = "avx512", feature(stdarch_x86_avx512, avx512_target_feature))]
#[path = "../../../../core/vector/operations/kernels.rs"]
mod kernels;
use kernels::{f8_stats, f8_stats_scalar};
use std::time::Instant;

fn pseudo_random_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

fn percentile(sorted_ns: &[u128], pct: f64) -> u128 {
    if sorted_ns.is_empty() {
        return 0;
    }
    let idx = ((sorted_ns.len() as f64 - 1.0) * pct) as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)]
}

fn main() {
    let mut flags = String::new();
    #[cfg(target_arch = "x86_64")]
    {
        flags = format!(
            "avx2={} avx512f={} avx512bw={}",
            std::is_x86_feature_detected!("avx2"),
            std::is_x86_feature_detected!("avx512f"),
            std::is_x86_feature_detected!("avx512bw")
        );
    }
    #[cfg(target_arch = "aarch64")]
    {
        flags = format!("neon={}", std::arch::is_aarch64_feature_detected!("neon"));
    }
    // Correctness sweep first.
    for dims in [0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 100, 384, 512, 1536, 4096] {
        let q1 = pseudo_random_bytes(dims, 0x1234 ^ dims as u64);
        let q2 = pseudo_random_bytes(dims, 0x9876 ^ dims as u64);
        assert_eq!(f8_stats(&q1, &q2), f8_stats_scalar(&q1, &q2), "dims={dims}");
    }
    println!("correctness: OK ({flags})");
    // Timing: per-iter durations -> percentiles + throughput.
    for dims in [512usize, 1536, 4096] {
        let q1 = pseudo_random_bytes(dims, 42);
        let q2 = pseudo_random_bytes(dims, 43);
        let iters = 2000usize;
        let mut times_ns: Vec<u128> = Vec::with_capacity(iters);
        for _ in 0..iters {
            let start = Instant::now();
            let r = f8_stats(&q1, &q2);
            times_ns.push(start.elapsed().as_nanos());
            std::hint::black_box(r);
        }
        times_ns.sort_unstable();
        let total: u128 = times_ns.iter().sum();
        let mean = total / iters as u128;
        let elems_per_sec = (dims as u128 * iters as u128) * 1_000_000_000 / total.max(1);
        let vmhwm = std::fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .unwrap_or("VmHWM: unknown")
            .to_owned();
        println!(
            "dims={dims} iters={iters} mean_ns={mean} p50_ns={} p95_ns={} p99_ns={} Gelem_s={:.3} {vmhwm}",
            percentile(&times_ns, 0.50),
            percentile(&times_ns, 0.95),
            percentile(&times_ns, 0.99),
            elems_per_sec as f64 / 1e9
        );
    }
    println!("PROBE-OK");
}
