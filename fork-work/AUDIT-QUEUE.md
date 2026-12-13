# Work queue

Statuses: TODO / CLAIMED / BLOCKED / REVIEW / VERIFIED. Claim in a coordinated update; record owner, worktree, base SHA, evidence and integration SHA. This file is a registry, not a distributed lock: use an atomic coordination mechanism if agents run concurrently.

| ID | Task | Dependencies for completion | Status |
|---|---|---|---|
| T00 | Baseline / CI | — | VERIFIED |
| T01 | WAL | T00 | REVIEW |
| T02 | DISTINCT | T00 | REVIEW |
| T03 | GROUP BY | T00 | REVIEW |
| T04 | JSONB | T00 | REVIEW |
| T05 | Memory | T00 | REVIEW |
| T06 | Vector primitives | T00 | REVIEW |
| T07 | TurboQuant | T06 | REVIEW |
| T08 | Matryoshka | T06,T07 | REVIEW |
| T09 | Dense cache | T06,T20 (snapshot contract) | REVIEW |
| T10 | ANN planner | T06,T08,T09 | REVIEW |
| T11 | Tantivy | T00 | REVIEW |
| T12 | Hybrid search | T10,T11,T20 | REVIEW |
| T13 | Embedding API | T00 | REVIEW |
| T14 | Query IR | T00 | REVIEW |
| T15 | Semantic cache | T14 | REVIEW |
| T16 | PGO | T14,T15 | REVIEW |
| T17 | Query fusion | T03,T14,T15,T16 | TODO |
| T18 | Compute API | T06 | REVIEW |
| T19 | Elasticsearch frontend | T04,T11,T12 | REVIEW |
| T20 | MVCC/recovery | T00,T01 for final verification | REVIEW |
| T21 | Observability | T00 | REVIEW |
| T22 | NedoBot | T00,T01,T11,T12,T20 for production | TODO |
| T23 | Downstream apps | T00 (integration measured at 8643744a0c) | REVIEW |
| T24 | DB diagnostics & compression | T00 | REVIEW |
| T25 | Adaptive storage lifecycle | T24 | REVIEW |

Dependencies are gates for completion, not a ban on early independent research. Re-run affected workloads after integration. T19 and T21 do not block T22.

Coordination log:

- T00: owner=main session, worktree=/home/arch/turso-work/turso branch=t00-baseline, base=fork main 0a340583eabbfeaea1f64c63290f85ec62b64173, evidence=fork-work/reports/T00-baseline.md, status CLAIMED->REVIEW->VERIFIED 2026-12-11, integration=e259ea821253c030d35072f852b317a978f75c4e, review=APPROVE-WITH-FIXES applied.
- T01: owner=main session (+T01 research/correctness subagent ses), worktree=wt/t01-wal (pending audit choice c455f9b vs t16/bounded-memory-wal), base=fork main 0a340583ea, CLAIMED 2026-12-11.
- T11: owner=main session (+T11 research subagent ses), worktree=wt/t11-tantivy (pending audit), base=fork main 0a340583ea, CLAIMED 2026-12-11.
- T01: branches t01-wal-streaming 896134797a+8e4272c53a pushed; review APPROVE-WITH-FIXES, fix done; RSS/Quint/lost-ack gates open; evidence fork-work/reports/T01-wal-streaming.md.
- T11: branches t11-composite-top-k (48df0fc951,9a9fa9fb72,4d7fb6fb7c) + t11-ru-tokenizer (...+c285a1225f) pushed; review APPROVE-WITH-FIXES both; benchmark gate open; evidence fork-work/reports/T11-tantivy-fts.md.
- T02: owner=main session (+research subagent), worktree=wt/t02-distinct pending audit, base=0a340583ea, CLAIMED 2026-12-11.
- T03: owner=main session (+research subagent), worktree=wt/t03-groupby pending audit, base=0a340583ea, CLAIMED 2026-12-11.
- Disk: deleted regenerable lab target dirs (~56G) after preservation pushes/patch exports; sources intact; free space 44G->100G on 2026-12-11.
- T02: branch t02-distinct 40be9b98a2+f356fc824f pushed; hashtests 56/56, integration distinct 9 PASS, diff PASSx3; RSS gate + planner covering-index + radix port open; evidence fork-work/reports/T02-adaptive-distinct.md.
- T02: review APPROVE-WITH-FIXES applied in 62c65c3fd1; remains REVIEW (RSS gate, planner, radix open).
- T03: branch t03-hash-agg slice A 1f24110674 pushed (merge_agg_payload); review pending; slices B/C open; evidence fork-work/reports/T03-groupby.md.
- T03: slice A fixes 610db46fd1 (prev BLOCK: NaN/ovrfl) + B1 afd60e23a0 pushed; combined re-review pending; opcodes/translator/bench open.
- T03: slices B2 9c44487da9 (review APPROVE-WITH-FIXES) + C eddc5cd69d pushed; spill test PASS, groupby sqltests hash-on 12 tie-order fails in default only, bench debug hash 1.94s/53MiB vs sorter 3.00s/125MiB; C re-review pending; tie-break/overflow/fuzz/release-bench open.
- T03: slice C review APPROVE-WITH-FIXES (F1/F3/F4) fixed in 5f641c102a pushed; bench debug hash 1.94s/53MiB vs sorter 3.00s/125MiB (1M/1k groups); remains REVIEW (tie-break, overflow deviation, fuzz, release bench).
- T04: owner=main session (+research subagent), worktree=wt/t04-jsonb pending audit, base=0a340583ea, CLAIMED 2026-12-12.
- T06: owner=main session (+research subagent), worktree=wt/t06-vector pending audit, base=0a340583ea, CLAIMED 2026-12-12.
- T06: branch t06-vector e26408fcbe+b76d479142+fbc1897c34+09cb51234e pushed; review APPROVE-WITH-FIXES applied; bench quick-mode recorded; REVIEW (full bench, cross-arch gates).
- T04: branch t04-jsonb 339166486b+95656b18ed+ece7e336a9 pushed; review APPROVE-WITH-FIXES staged/unwired, BLOCK wiring pending translation+materialization design; evidence fork-work/reports/T04-compact-jsonb.md.
- T05/T13/T14/T21: owner=main session (+research subagents), base=0a340583ea, CLAIMED 2026-12-12, worktrees pending audits.
- T05: slice A e078a747c8 pushed (workspace check now passes incl. memory-benchmark; mvcc 100k committed 256 B/row); REVIEW pending review.
- T13: slice 1 d0c725a022 pushed (core/embedding API+cache+mock tests 6 PASS); REVIEW pending review.
- T21: suite slice 1 pushed on t21-observability (smoke 10k all variants + main 100k A/C; debug-vs-release caveat; sqlite Q2 anomaly flagged); REVIEW pending review.
- T14: slice 1 const-fold pushed on t14-query-ir (unit 5 + sqltest 5/5 PASS); REVIEW pending review.
- T05/T13/T14/T21: reviews APPROVE-WITH-FIXES; fixes pushed (t05 bb581009e, t13 b091029d7, t14 d21599448, t21 55cb83595 rerun verified); all remain REVIEW pending gates in reports.
- T07/T18: owner=main session (+research subagents), base=0a340583ea, CLAIMED 2026-12-12, worktrees pending audits. T02 planner slice in progress on t02-distinct.
- T02: planner slice ec0b2ec44f pushed (EXPLAIN-verified covering index for DISTINCT); remains REVIEW (RSS gate, radix open, planner review pending).
- T07: slice 1 c39f207633 pushed (turboquant module, unit 5 PASS, bench quick 4.6us est_ip3/512); REVIEW pending review.
- T18: slice 1 07af2ff466 pushed (batch_compute kernels, unit 7 PASS both feature modes, bench quick 178us dist_batch 4096x384); REVIEW pending review.
- T07: BLOCK fixes 09e94ecc3f pushed (QJL sqrt(D2) normalization, slope test fails-without-fix verified); remains REVIEW.
- T18: review fixes 31f569ca21 pushed (row filter, NaN keys, bench composition + comparative numbers); remains REVIEW.
- T08/T20: owner=main session (+research subagents), base=0a340583ea, CLAIMED 2026-12-12, worktrees pending audits.
- T08: slice 1 38f31d228e pushed (cascade evaluator on T06 tip; Gemma512 corpus NDCG@128 0.674 survival 0.960, ExactBounded survivor frac 1.0 at 128); REVIEW pending review.
- T20: audit slice 460db66ce3 pushed (checkpoint 7/7 + write-failure 4/4, limbo_sim seeds, synctest 82 pass/2 skip, VACUUM backup smoke both modes); REVIEW pending review.
- INTEGRATION: branch `integration` pushed (all task branches merged, only benches/Cargo.toml conflicts resolved); workspace check + turso_core lib 2014 PASS + targeted suites PASS. AVX-512 execution verified on new-laptop (Zen5) and old-laptop (Zen4) via SSH probes + real crate tests. See fork-work/reports/INTEGRATION.md.
- T08/T20: reviews APPROVE-WITH-FIXES; T08 fixes already in 25d5133518 (merged to integration, matryoshka tests pass there), T20 text fixes 05af44b52f pushed. Both remain REVIEW. T07 re-review pending.
- T09: slice 1 a8c386255a+0e90c8aa68 pushed on t09-dense-cache (stacked on T08); standalone dense prefix cache, token validation, 4 unit PASS, bench scan 367us vs record-decode proxy 636us (4096x128 quick); REVIEW pending review; evidence fork-work/reports/T09-dense-cache.md.
- T15: slice 1 866ebce3cf pushed on t15-semantic-cache (on pin; opt-in bounded plan cache + count_changes/dml_require_where generation-bump fix with fail-without-fix evidence); 7 integration PASS, bench prepare 15.9us->10.9us quick; REVIEW pending review; evidence fork-work/reports/T15-semantic-cache.md.
- Reviews launched: T09, T15, T18 multi-arch re-review (parallel subagents).
- T09/T15/T18: reviews APPROVE-WITH-FIXES; fixes pushed (t09 debe69bb93, t15 d6a13f2f86, t18 b3c574ad47 + t06 gating 5ddd4f2b43; stable --all-features verified on t06/t18; AVX-512 probe executed PROBE-OK on Zen5+Zen4, NEON qemu PROBE-OK, WASM node PROBE-OK). T07 re-review APPROVE-WITH-FIXES fixes in 34d4636e80. All remain REVIEW.
- INTEGRATION: merged t06 gating, t18 multi-arch+fixes, t09, t15 (conflicts: core/lib.rs avx512 attr, benches/Cargo.toml — resolved keeping all entries); stable --all-features check PASS; plan_cache 12 PASS + vector slices 18 PASS in integration; pushed 8643744a0c.
- T10: audit done (new dense index method toy_vector_dense plan; planner recognition exists, no optimizer changes needed; exact-by-default contract + EQP disclosure). Implementation next, stacked on t09 tip.
- T23: slice 1 pushed on t23-downstream-apps (908241a5af base); Toasty/Burn/Readest/Cognee measured fork-vs-upstream-pin-vs-app-pinned (see T23 report); Cheers format-flip gate PASS on fork; review APPROVE-WITH-FIXES applied. Spice excluded (no Turso dep), Probe deferred (API migration). Evidence fork-work/reports/T23-downstream-apps.md.
- T10: slice 1 51666859cc+841474e103 pushed on t10-ann-planner (stacked on t09); toy_vector_dense index method (exact-by-default, WITH oversample/prefix approx opt-in, EQP disclosure, snapshot-token cache). 8/8 new tests PASS, vector regression 14/14, bench approx 3.18ms vs scan 15.2ms (20kx384 quick), exact indexed 16.5ms parity. REVIEW pending review; evidence fork-work/reports/T10-adaptive-ann.md. T12 audit launched.
- T10: review BLOCK (dirty publish in write tx) fixed in cb74bdffe7 with fail-without-fix regression tests (WAL DELETE/INSERT-inside-tx, MVCC savepoint); 12/12 PASS. Merged into integration 05dde7a8bb (all-features check + dense tests PASS there), pushed. Remains REVIEW.
- T16: slice-1 PGO experiment started on t16-pgo (from integration 8643744a0c): llvm-tools-preview installed for 1.88 (LLVM 20.1.5), baseline+instrument builds OK, but instrumented tursodb segfaults during profile flush at exit (also SELECT 1, also -Clto=no) leaving unmergeable profraw. Use-stage/eval pending diagnosis. Goal acceptance (in-engine profiler) NOT met by compiler PGO alone.
- T12: slice 1 e519e9fead+7e77ff3db6 pushed on t12-hybrid-search, merged to integration eb9fba94fd. SQL-level RRF recipe (zero core changes), 9/9 oracle/EQP/negative/MVCC/NULL tests PASS, hybrid.sqltest 2 PASS, manual section. Review APPROVE-WITH-FIXES applied (manual wording, dense-WHERE test, oracle tiebreaks). Remains REVIEW; weighted fusion/pushdown/adaptive Top-K/RuBQ bench deferred. Evidence fork-work/reports/T12-hybrid-search.md.
- T16: compiler-PGO experiment BLOCKED — instrumented tursodb segfaults in compiler-rt profile flush at exit (1.88 and 1.95, +/-LTO/mimalloc/nodelete), profraw unmergeable; use/eval never ran, no perf claim. In-engine profiler goal acceptance unimplemented. Evidence fork-work/reports/T16-workload-pgo.md + branch t16-pgo logs.
- T19: slice 1 f65233ce40+3ee1066e49 pushed on t19-elasticsearch-frontend, merged to integration eaf78042d2. New opt-in turso_search_http crate (ES subset: CRUD/bulk/mappings/_search match/term/bool/range/query_string-subset/sort/pagination/exact knn; explicit 400s elsewhere; zero core diff). Review BLOCK (mutex not held across handle, token fail-open, silent ignores) fixed with regression tests; 14/14 PASS, clippy clean, socket bench bulk 657 docs/s + search p50 2.5ms. Remains REVIEW (aggs/hybrid/per-field analyzers deferred). Evidence fork-work/reports/T19-elasticsearch-frontend.md.
- T17/T22 audits done; T22 slice1a verification pushed to main reports (RuBQ NDCG 0.3690 vs 0.3637 baseline, lab DB copy opens with 2,260,410 rows, originals untouched).
- T17: slice 1 pushed on t17-query-fusion, merged to integration ff8a354137. Advice-only workload linter (parse-only grouping findings) + 8 boundary tests (reset recompute, spill, plan-cache freshness, JSON reset, IVM commit/rollback, linter skip rules). Review APPROVE-WITH-FIXES applied (exact IVM asserts, multi-statement tail reporting, attach/detach volatile, VALUES/compound exclusion). Bench baseline recorded (cache on/off parity, no claim). Automatic fusion deferred (no data version on pin). Evidence fork-work/reports/T17-query-fusion.md.
- T22 slice1c: RuBQ hybrid bench in scratch harness — BM25 NDCG@10 0.3690, dense-approx 0.6560, RRF(equiponderant k=60) 0.5161 (worse than dense-only at top-10, best recall@100 0.9290). Honest negative for equal-weight RRF; weighted fusion is the follow-up. Production switch still NOT performed (needs owner permission).
- T16: compiler-PGO loop completed via -Cinstrument-coverage training route (profile-generate segfaults in compiler-rt flush on 1.88+1.95 regardless of LTO/mimalloc/link flags). Held-out T21 eval: PGO ingest ~40% SLOWER than plain release on every variant/round (seeds 3737/9999), queries unchanged — negative result per pre-registered threshold, no profile changes adopted. Goal's in-engine profiler remains unimplemented. Evidence fork-work/reports/T16-workload-pgo.md.
- T21: release-profile rerun (seed1729 100k A/C/D): ingest 2.26-2.81s (35-44k rows/s, ~25x debug), peak RSS 54-80MiB. Debug caveat closed for ingest numbers. Remains REVIEW (retention/Q6 gates open).
- ARCHIVE STATE: T00 VERIFIED; T01-T15, T17-T23 REVIEW (slice-level acceptance met, per-report gates remain); T16 REVIEW with negative compiler-PGO result (in-engine profiler unimplemented). No TODO tasks remain except owner-gated items (T22 production switch) and deferred sub-items recorded in reports.
- Gates closed by measurement (release, integration lineage): T01 RSS-at-scale 1M/5M/10M rows = 50.4/62.9/78.8 MiB peak (streaming bounded); T02 DISTINCT covering 0.154s/42MiB vs 0.40s no-cover (5M rows); T03 hash-agg release 0.139s/44MiB vs sorter 0.249s/92-98MiB (1M rows). Reports updated; raw logs under reports/raw/T01|T02|T03.
- Owner priorities (2026-12-12 review): (1) persistent TurboQuant + compressed reranking — two-stage ip3@100 = 0.9967 recall measured, storage/persistence + compressed rerank representation next; (2) DB size attribution — 1M rows: 47.6 B/row vs 34.9 B payload, freelist 0, overhead is record framing not fragmentation (T01 report); (3) unified data/snapshot versioning (blocks T15 L3/T17 reuse — design needed, no data_version on pin); (4) T17 automatic fusion (needs #3); (5) in-engine workload profiler (T16 goal, unimplemented); (6) Candle provider + embedding operators; (7) Redis/Valkey benchmarks. Production switch remains owner-gated.
- T06 full (non-quick) vector_benchmark on current integration recorded (f32_cos 15.5ns@8d..175.6ns@1536d; f8_cos 26.7ns@8d..256.6ns@1536d). T03 fuzz differential: 200 randomized GROUP BY queries (NULLs/floats/HAVING/WHERE) hash vs sorter outputs byte-identical; tie-order-under-ORDER-BY-agg deviation remains documented. Both pushed.
- T03 tie-break gate CLOSED: hash emit sorted by planner group-key orders (non-spilled global, spilled global-collect under 64MiB cap); regression test fails without sort (hash order) and passes with it; 4 named sqltest tie failures fixed, remaining hash-on failures are pre-existing snapshot drift. Merged to integration 1a9c59c539, clippy clean. Fuzz differential (200 queries identical) recorded earlier. Remains REVIEW (overflow-cancellation deviation documented).
- T02 cardinality cliff FIXED: spilled DISTINCT dup-check is now O(1) via per-partition hash-count index (was O(buffer) per insert): 1M keys DISTINCT 29s->1.77s, count-distinct 28.5s->0.43s (5M rows). 56 hash_table tests + distinct integration PASS, merged to integration. Radix estimator port still deferred (unrelated to the cliff).
- T07 paper+retrieval+PBQ closed slices (2026-12-13): original TurboQuant (Haar QR+Gaussian QJL, b=1, malformed validation) implemented+reviewed (2b0cab6356, c1fe3c6199; 15 tests, Thm.1 distortions match, Hadamard-QJL sparse counterexample reproduced). MIRACL 768d dumps embedded on station (RU 261280/1252, EN 257891/799, SHA256 in report). Uniform matrix + extended PBQ matrix (14 presets x2 languages, all metrics): MSE blocks dominate Prod at every budget; TQ3tail-mse 404B recall 0.9343/0.9168; Balanced-mse 372B NDCG 0.8421/0.7317. PreparedQuery rotations added (7ea3b692e3). Open: §4 kernel promotion to core + NEON/WASM/AVX-512 (AVX2 done in prototype, Balanced scan p50 6.0ms vs <=10ms stretch gate MET 2026-12-13, parity ΔNDCG=0.0000; commits 95cb378ad8+8c416aed78; blocked top-K + int-dot executor 4.2-4.4ms in 4a8e579cbd; uniform MSE4 ADC 516-523ms/query confirms PBQ speed case), versioned block-major storage slice (default candidate TQ3tail-mse 408B persistent incl. fp8 normsq), Anatase DB size attribution. Status remains REVIEW (format not frozen).
- T07 persistence slice landed (2026-12-13): kernels promoted to core (7ff7eb54a2), persistent block-major store v1 (04e7044fee, merged integration 424270c472): PBQSTOR v1 atomic publish + CRC validation, MIRACL end-to-end RU 106,602,496B recall 0.9346/NDCG 0.8447 scan p50 4.89ms, EN 105,219,784B 0.9160/0.7377 4.83ms. TQ3tail int-dot measured directly (4.4/4.2ms). Open: B-tree/blob integration w/ snapshot/WAL/MVCC, NEON/WASM/AVX-512 kernels.
- T24 opened (2026-12-13): Anatase attribution on copy (385MB file: text payload 152.1MB bytes, FTS live 92.8MB, freelist 90.4MB; VACUUM correct — remaining 66.5MB freelist is FTS-index-build residue, fresh-build reproduced); text compression bounds (chunked64KiB len-prefixed zstd-3 57.4MB/0.378x recommended, per-record dict adaptive 91.6MB/0.602x); dbstat designed (dbpage.rs pattern), implementation pending next slice. Evidence fork-work/reports/T24-dbstat-vacuum-compression.md.
- Upstream lag (checked 2026-12-13): integration 753 behind / 166 ahead of upstream/main; merge-base 0a340583ea (2026-12-05), upstream tip f015625af0 (2026-12-12). Sync slice pending; dbstat + FTS-build residue fix are upstream-PR candidates ONLY with explicit owner permission (fork contract).
- T07 hardening (2026-12-13, owner BLOCK): AVX2 FP8 kernels read exactly 128 coords unchecked — OOB when head<128; fixed via len==128 dispatch guard + regression test verified fail-without-fix (1fac7245ea). Store: packed_len-vs-codec validation, section overlap checks, fsync propagation, unique tmp names, unix mmap lazy reads (warm p50 4.5ms; cold first scan 1.8s = synchronous QD1 mmap faults, batched pread/async is the follow-up) (2380e5bf3f, integration 1ca8d34f2e).
- T07 SIMD boundary + PBQ IO (2026-12-13): dependency-free turso_vector_simd crate (7a68980103) is the production dot path (archmage stays opt-in experiment; hand kernels retained as A/B baseline). Independent hard review: 2 BLOCKERs fixed (QuantizedQuery8 -128 abs hole; WASM lane mispairing), M1-M3 + residuals closed; Miri 6/6 clean. PBQ store format v2 (per-section CRC, codec/codebook versions, optional rowids, v1 readable; 118988b585). Cold scan decomposed: HDD-bound (62MB/s; head pread 0.62s + tail faults 1.2s ≈ 1.8s cold vs 4.6ms warm; readahead no help) — batched async IO deferred to pager-integration slice.
- T24 dbstat IMPLEMENTED (2026-12-13, 72dff72f72): core/dbstat.rs vtab (cli_only, dbpage pattern); differential vs SQLite 3.55 exact match incl. overflow/freeblock pages; Anatase copy reconciles (messages 49,146pp, FTS live 19,466pp) and exposes 3,270 orphan pages. Open: FTS-build freelist residue fix (16,238pp, separate patch; upstream PR only with permission), chunked-zstd storage slice, compressed page cache.
- T25 opened (2026-12-13): Adaptive Storage Lifecycle design from Telegram Android (clearLocalDatabase + messages_holes), TDLib StorageManager/FileGcWorker, ZLeanStore/InnoDB/ZIPVFS precedents — HOT/WARM/COLD tiers, content-aware codecs, cost model, recoverable-range Lookup trichotomy (Hit/NotFound/NotCached) with hard SQL-completeness boundary. Slices: T24.1 dbstat, T24.2 FTS residue fix, T24.3 chunked zstd, T24.4 compressed page cache (RAM-only), T24.5 persistent compressed pages, T25 recoverable cache. Evidence fork-work/reports/T25-adaptive-storage-lifecycle.md.
- T07 safe-SIMD evaluation (2026-12-13): archmage+magetypes backend behind experimental `simd-lib` feature (branch t07-simd-lib a9552b1416, merged integration b7866cceec); hand-written AVX2 preserved as default A/B. Gate MET: MIRACL scan 4.6 vs 4.4ms baseline (+4.5%), recall/NDCG identical, differential tests pass, WASM builds, NEON compile-checked via probe crate, AVX-512 zmm body verified in binary. Fearless SIMD evaluated at API level (fallback candidate). Caveat: deps need rustc 1.89 vs pinned 1.88 (feature-off builds unaffected, verified); adoption requires toolchain-bump decision. ADC kept scalar (gather evaluated).
