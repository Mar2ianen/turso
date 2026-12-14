//! Conformance runner binary for non-native targets
//! (aarch64 under QEMU, wasm32 under Node WASI).
//!
//! Usage: conformance [iterations] [exhaustive=0|1] [seed]
//! Defaults: 10M iterations, exhaustive on, fixed seed.

fn main() {
    // wasm32-unknown-unknown has no argv/env access; use the
    // fixed defaults there (the Node runner calls `main`).
    #[cfg(target_arch = "wasm32")]
    {
        let stats = turso_vector_simd::conformance_run(0x5EED_0010_0000_0001, 10_000_000, true);
        println!("CONFORMANCE PASS stats={stats:?}");
        return;
    }
    #[allow(unreachable_code)]
    let args: Vec<String> = std::env::args().collect();
    let iterations: u64 = args
        .get(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000_000);
    let exhaustive: bool = args.get(2).and_then(|s| s.parse::<u32>().ok()).unwrap_or(1) != 0;
    let seed: u64 = args
        .get(3)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5EED_0010_0000_0001);
    println!(
        "CONFORMANCE start backend={:?} backends={:?} iterations={iterations} exhaustive={exhaustive} seed={seed:#x}",
        turso_vector_simd::backend(),
        turso_vector_simd::conformance_backends()
    );
    let stats = turso_vector_simd::conformance_run(seed, iterations, exhaustive);
    println!("CONFORMANCE PASS stats={stats:?}");
}
