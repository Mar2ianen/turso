//! Matryoshka (nested-prefix) cascade scoring (T08 slice 1).
//!
//! Prefix scores are renormalized cosines over the first `k`
//! coordinates (for f32 and Float8 alike), which is the only correct
//! way to score truncated embeddings: raw prefix dot products on unit
//! vectors systematically shrink with `k`. Two cascade modes:
//!
//! - `ExactBounded`: branch-and-bound with a Cauchy-Schwarz upper
//!   bound on the suffix contribution. Pruning is provably exact for
//!   dot-product top-k (up to exact score ties).
//! - `ApproxTopN`: fixed candidate count from prefix scores, then
//!   exact rerank. Approximate by construction; callers must not
//!   present it as exact search.
//!
//! Float8 prefixes reuse the global per-vector alpha/shift with the
//! coordinate count `k` in place of full dims (the shift term counts
//! summed coordinates). Quantized-prefix pruning has no exact bound
//! here and is measured empirically instead.
//!
//! TurboQuant prefixes are explicitly out of scope for this slice: a
//! global rotation mixes all coordinates, so the first k codes are not
//! a quantization of the input prefix (blockwise rotation is a later
//! variant and must not be labeled original TurboQuant).

use crate::vector::operations::kernels::f8_stats;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatryoshkaError {
    DimensionMismatch,
    InvalidPrefix,
    InvalidNorm,
}

impl std::fmt::Display for MatryoshkaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DimensionMismatch => write!(f, "matryoshka dimension mismatch"),
            Self::InvalidPrefix => write!(f, "matryoshka prefix length out of range"),
            Self::InvalidNorm => write!(
                f,
                "matryoshka document norm must be finite and non-negative"
            ),
        }
    }
}

impl std::error::Error for MatryoshkaError {}

type Result<T> = std::result::Result<T, MatryoshkaError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CascadeMode {
    ExactBounded,
    ApproxTopN(usize),
}

/// Renormalized cosine over equal-length prefixes. Both-zero -> 1.0,
/// one-zero -> 0.0 (existing dense-cosine conventions).
pub fn prefix_cosine_f32(q: &[f32], d: &[f32]) -> f64 {
    debug_assert_eq!(q.len(), d.len());
    let (mut dot, mut nq, mut nd) = (0.0f64, 0.0f64, 0.0f64);
    for (a, b) in q.iter().zip(d.iter()) {
        let (a, b) = (*a as f64, *b as f64);
        dot += a * b;
        nq += a * a;
        nd += b * b;
    }
    if nq == 0.0 && nd == 0.0 {
        return 1.0;
    }
    if dot == 0.0 {
        return 0.0;
    }
    dot / (nq * nd).sqrt()
}

/// Float8 prefix cosine reusing global alpha/shift; `k` is the prefix
/// length (slice length), NOT the full vector dims. Zero-norm inputs
/// follow the dense f32 prefix conventions here (both-zero -> 1.0,
/// one-zero -> 0.0), which diverges from `vector_f8_distance_cos`
/// (no guard, NaN similarity result).
pub fn prefix_cosine_f8(
    q1: &[u8],
    q2: &[u8],
    alpha1: f32,
    shift1: f32,
    alpha2: f32,
    shift2: f32,
) -> f64 {
    debug_assert_eq!(q1.len(), q2.len());
    let k = q1.len() as f64;
    let (sum1, sum2, sumsq1, sumsq2, doti) = f8_stats(q1, q2);
    let (a1, a2) = (alpha1 as f64, alpha2 as f64);
    let (s1, s2) = (shift1 as f64, shift2 as f64);
    let dot = a1 * a2 * doti as f64 + a1 * s2 * sum1 as f64 + a2 * s1 * sum2 as f64 + s1 * s2 * k;
    let norm1 = a1 * a1 * sumsq1 as f64 + 2.0 * a1 * s1 * sum1 as f64 + s1 * s1 * k;
    let norm2 = a2 * a2 * sumsq2 as f64 + 2.0 * a2 * s2 * sum2 as f64 + s2 * s2 * k;
    if norm1 <= 0.0 && norm2 <= 0.0 {
        return 1.0;
    }
    if norm1 <= 0.0 || norm2 <= 0.0 || dot == 0.0 {
        return 0.0;
    }
    dot / (norm1 * norm2).sqrt()
}

fn dot_f64(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (*x as f64) * (*y as f64))
        .sum()
}

fn norm_sq_f64(a: &[f32]) -> f64 {
    a.iter().map(|x| (*x as f64) * (*x as f64)).sum()
}

/// Dot-product cascade over a flat row-major f32 corpus.
///
/// `doc_total_norms[i]` must upper-bound ||row i|| over all `dims`
/// (f32 norms rounded down by the sqrt-then-cast can undershoot the
/// true norm slightly; the bound adds a small epsilon slack, and
/// callers should still prefer norms computed in f64 then rounded up).
/// Non-finite or negative norms are rejected. Returns
/// (top indices+exact scores sorted score-desc/index-asc,
/// survivors that were exactly scored).
pub fn cascade_topk_dot(
    corpus: &[f32],
    dims: usize,
    doc_total_norms: &[f32],
    query: &[f32],
    prefix: usize,
    topk: usize,
    mode: CascadeMode,
) -> Result<(Vec<(usize, f64)>, usize)> {
    if dims == 0
        || corpus.len() % dims != 0
        || query.len() != dims
        || doc_total_norms.len() != corpus.len() / dims
    {
        return Err(MatryoshkaError::DimensionMismatch);
    }
    if prefix == 0 || prefix > dims {
        return Err(MatryoshkaError::InvalidPrefix);
    }
    if doc_total_norms.iter().any(|n| !n.is_finite() || *n < 0.0) {
        return Err(MatryoshkaError::InvalidNorm);
    }
    if topk == 0 {
        return Ok((Vec::new(), 0));
    }
    let rows = corpus.len() / dims;
    let q_prefix = &query[..prefix];
    let q_prefix_norm_sq = norm_sq_f64(q_prefix);
    let q_total_sq = norm_sq_f64(query);
    let q_suffix_sq = (q_total_sq - q_prefix_norm_sq).max(0.0);

    // Pass 1: prefix dots and norms for every row.
    let mut prefix_info: Vec<(f64, f64)> = Vec::with_capacity(rows);
    for i in 0..rows {
        let row = &corpus[i * dims..(i + 1) * dims];
        let pdot = dot_f64(q_prefix, &row[..prefix]);
        let pn2 = norm_sq_f64(&row[..prefix]);
        prefix_info.push((pdot, pn2));
    }

    let exact_score = |i: usize| -> f64 { dot_f64(query, &corpus[i * dims..(i + 1) * dims]) };

    let mut survivors: Vec<usize> = Vec::new();
    let mut survivor_scores: Vec<f64> = Vec::new();
    match mode {
        CascadeMode::ApproxTopN(n) => {
            let mut scored: Vec<(usize, f64)> = prefix_info
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let row = &corpus[i * dims..i * dims + prefix];
                    (i, prefix_cosine_f32(q_prefix, row))
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            survivors.extend(scored.iter().take(n).map(|(i, _)| *i));
        }
        CascadeMode::ExactBounded => {
            // Branch and bound in index order; threshold is the k-th
            // best exact score found so far, maintained in a bounded
            // heap (the smallest retained score is the threshold).
            // Survivor exact scores are stored once and reused below.
            #[derive(PartialEq)]
            struct ScoreOrd(f64);
            impl Eq for ScoreOrd {}
            impl PartialOrd for ScoreOrd {
                fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                    Some(self.cmp(other))
                }
            }
            impl Ord for ScoreOrd {
                fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                    self.0.total_cmp(&other.0)
                }
            }
            let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<ScoreOrd>> =
                std::collections::BinaryHeap::with_capacity(topk);
            let mut threshold = f64::NEG_INFINITY;
            for (i, (pdot, pn2)) in prefix_info.iter().enumerate() {
                let d_suffix_sq = ((doc_total_norms[i] as f64).powi(2) - pn2).max(0.0);
                let ub_raw = pdot + (q_suffix_sq * d_suffix_sq).sqrt();
                // Epsilon slack for f64 rounding and f32-supplied norms.
                let ub = ub_raw + 1e-9 * (1.0 + ub_raw.abs());
                if ub < threshold {
                    continue;
                }
                survivors.push(i);
                survivor_scores.push(exact_score(i));
                heap.push(std::cmp::Reverse(ScoreOrd(
                    survivor_scores[survivor_scores.len() - 1],
                )));
                if heap.len() > topk {
                    heap.pop();
                }
                if heap.len() == topk {
                    threshold = heap.peek().expect("heap full").0 .0;
                }
            }
        }
    }

    let mut results: Vec<(usize, f64)> = if matches!(mode, CascadeMode::ExactBounded) {
        survivors.iter().copied().zip(survivor_scores).collect()
    } else {
        survivors.iter().map(|&i| (i, exact_score(i))).collect()
    };
    results.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    results.truncate(topk);
    let evaluated = survivors.len();
    Ok((results, evaluated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::operations::convert::vector_convert;
    use crate::vector::vector_types::VectorType;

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

    #[test]
    fn prefix_cosine_renormalizes() {
        let q = pseudo_random_unit(64, 1);
        let d = pseudo_random_unit(64, 2);
        let scaled: Vec<f32> = d[..32].iter().map(|x| x * 7.5).collect();
        assert!(
            (prefix_cosine_f32(&q[..32], &scaled) - prefix_cosine_f32(&q[..32], &d[..32])).abs()
                < 1e-6
        );
        assert_eq!(prefix_cosine_f32(&[0.0; 4], &[0.0; 4]), 1.0);
        assert_eq!(prefix_cosine_f32(&[0.0; 4], &[1.0; 4]), 0.0);
    }

    #[test]
    fn f8_prefix_matches_dequantized_oracle() {
        let dims = 64;
        let x = pseudo_random_unit(dims, 11);
        let y = pseudo_random_unit(dims, 22);
        let vx = vector_convert(
            crate::vector::vector_types::Vector::from_f32(x.clone()),
            VectorType::Float8,
        )
        .unwrap();
        let vy = vector_convert(
            crate::vector::vector_types::Vector::from_f32(y.clone()),
            VectorType::Float8,
        )
        .unwrap();
        let (q1, a1, s1) = vx.as_f8_data();
        let (q2, a2, s2) = vy.as_f8_data();
        for k in [8usize, 32, 64] {
            let got = prefix_cosine_f8(&q1[..k], &q2[..k], a1, s1, a2, s2);
            // Dequantized-prefix oracle in f64.
            let deq = |q: &[u8], a: f32, s: f32| -> Vec<f64> {
                q.iter().map(|&v| a as f64 * v as f64 + s as f64).collect()
            };
            let d1 = deq(&q1[..k], a1, s1);
            let d2 = deq(&q2[..k], a2, s2);
            let dot: f64 = d1.iter().zip(&d2).map(|(a, b)| a * b).sum();
            let n1: f64 = d1.iter().map(|v| v * v).sum::<f64>().sqrt();
            let n2: f64 = d2.iter().map(|v| v * v).sum::<f64>().sqrt();
            let expected = dot / (n1 * n2);
            assert!(
                (got - expected).abs() < 1e-9,
                "k={k} got {got} expected {expected}"
            );
        }
    }

    #[test]
    fn cascade_exact_bounded_matches_brute_force() {
        let dims = 512;
        let rows = 200;
        let mut corpus = Vec::new();
        let mut norms = Vec::new();
        for i in 0..rows {
            let v = pseudo_random_unit(dims, 1000 + i as u64);
            norms.push(
                v.iter()
                    .map(|x| (*x as f64) * (*x as f64))
                    .sum::<f64>()
                    .sqrt() as f32,
            );
            corpus.extend_from_slice(&v);
        }
        for trial in 0..10u64 {
            let query = pseudo_random_unit(dims, 5000 + trial);
            let (got, evaluated) = cascade_topk_dot(
                &corpus,
                dims,
                &norms,
                &query,
                128,
                10,
                CascadeMode::ExactBounded,
            )
            .unwrap();
            let mut brute: Vec<(usize, f64)> = (0..rows)
                .map(|i| (i, dot_f64(&query, &corpus[i * dims..(i + 1) * dims])))
                .collect();
            brute.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            brute.truncate(10);
            assert_eq!(got.len(), brute.len(), "trial {trial}");
            for ((gi, gs), (bi, bs)) in got.iter().zip(&brute) {
                assert_eq!(gi, bi, "trial {trial} index");
                assert!((gs - bs).abs() < 1e-9, "trial {trial} score");
            }
            assert!(evaluated <= rows);
            let _ = evaluated;
        }
    }

    #[test]
    #[ignore = "env-gated lab corpus dump (T08_CORPUS_DIR), see fork-work/bench/t08/preprocess_dump.py"]
    fn matryoshka_corpus_eval() {
        // Single-pass scoring: per row, running f64 sums checkpointed at
        // 128/256/full dims give prefix cosines and the exact score in
        // one sweep. Evaluates at most 30 qrel'd queries.
        let dir = std::env::var_os("T08_CORPUS_DIR").expect("T08_CORPUS_DIR must be set");
        let read_f32 = |name: &str| -> Vec<f32> {
            let bytes = std::fs::read(std::path::Path::new(&dir).join(name)).unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        let meta = std::fs::read_to_string(std::path::Path::new(&dir).join("meta.json")).unwrap();
        let meta_num = |key: &str| -> usize {
            let pos = meta.find(key).unwrap();
            meta[pos + key.len()..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap()
        };
        let dims = meta_num("\"dims\":");
        let corpus = read_f32("corpus.bin");
        let queries = read_f32("query.bin");
        let query_ids: Vec<String> =
            std::fs::read_to_string(std::path::Path::new(&dir).join("query_ids.tsv"))
                .unwrap()
                .lines()
                .map(|s| s.to_owned())
                .collect();
        let rows = corpus.len() / dims;
        let doc_norms: Vec<f32> = (0..rows)
            .map(|i| norm_sq_f64(&corpus[i * dims..(i + 1) * dims]).sqrt() as f32)
            .collect();
        let mut qrels: std::collections::HashMap<String, Vec<(usize, f64)>> =
            std::collections::HashMap::new();
        for line in std::fs::read_to_string(std::path::Path::new(&dir).join("qrels.tsv"))
            .unwrap()
            .lines()
        {
            let mut it = line.split('\t');
            let (qid, doc, score) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            qrels
                .entry(qid.to_owned())
                .or_default()
                .push((doc.parse().unwrap(), score.parse().unwrap()));
        }
        let ndcg_at = |ranked: &[usize], rels: &[(usize, f64)]| -> f64 {
            let rel = |doc: usize| -> f64 {
                rels.iter()
                    .find(|(d, _)| *d == doc)
                    .map(|(_, s)| *s)
                    .unwrap_or(0.0)
            };
            let dcg: f64 = ranked
                .iter()
                .take(10)
                .enumerate()
                .map(|(i, doc)| rel(*doc) / ((i + 2) as f64).log2())
                .sum();
            let mut ideal: Vec<f64> = rels.iter().map(|(_, s)| *s).collect();
            ideal.sort_by(|a, b| b.total_cmp(a));
            let idcg: f64 = ideal
                .iter()
                .take(10)
                .enumerate()
                .map(|(i, s)| s / ((i + 2) as f64).log2())
                .sum();
            if idcg > 0.0 {
                dcg / idcg
            } else {
                0.0
            }
        };
        let topk_ids = |scores: &[(usize, f64)], k: usize| -> Vec<usize> {
            let mut v: Vec<(usize, f64)> = scores.to_vec();
            v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            v.into_iter().take(k).map(|(i, _)| i).collect()
        };
        let checkpoints = [128usize, 256];
        let mut ndcg_full = 0.0;
        let mut ndcg_prefix = [0.0f64; 2];
        let mut survival_128 = 0.0;
        let mut bounded_survivors = 0.0f64;
        let mut evaluated_q = 0usize;
        let max_queries = 30usize;
        for qi in 0..(queries.len() / dims).min(query_ids.len()) {
            if evaluated_q >= max_queries {
                break;
            }
            let Some(rels) = qrels.get(&query_ids[qi]) else {
                continue;
            };
            evaluated_q += 1;
            let query = &queries[qi * dims..(qi + 1) * dims];
            let mut full_scores: Vec<(usize, f64)> = Vec::with_capacity(rows);
            let mut prefix_scores: [Vec<(usize, f64)>; 2] =
                [Vec::with_capacity(rows), Vec::with_capacity(rows)];
            for i in 0..rows {
                let row = &corpus[i * dims..(i + 1) * dims];
                let (mut dot, mut nq, mut nd) = (0.0f64, 0.0f64, 0.0f64);
                let mut cp = 0usize;
                for (j, (&qv, &dv)) in query.iter().zip(row.iter()).enumerate() {
                    let (qv, dv) = (qv as f64, dv as f64);
                    dot += qv * dv;
                    nq += qv * qv;
                    nd += dv * dv;
                    if cp < checkpoints.len() && j + 1 == checkpoints[cp] {
                        let cos = if nq == 0.0 && nd == 0.0 {
                            1.0
                        } else if dot == 0.0 {
                            0.0
                        } else {
                            dot / (nq * nd).sqrt()
                        };
                        prefix_scores[cp].push((i, cos));
                        cp += 1;
                    }
                }
                full_scores.push((i, dot));
            }
            let exact_top10 = topk_ids(&full_scores, 10);
            ndcg_full += ndcg_at(&exact_top10, rels);
            for (idx, k) in checkpoints.iter().enumerate() {
                if *k > dims {
                    continue;
                }
                let ranked = topk_ids(&prefix_scores[idx], 100);
                ndcg_prefix[idx] += ndcg_at(&ranked, rels);
                if *k == 128 {
                    let survived = exact_top10
                        .iter()
                        .filter(|doc| ranked.contains(doc))
                        .count();
                    survival_128 += survived as f64 / exact_top10.len() as f64;
                }
            }
            let (_, evaluated) = cascade_topk_dot(
                &corpus,
                dims,
                &doc_norms,
                query,
                128,
                10,
                CascadeMode::ExactBounded,
            )
            .unwrap();
            bounded_survivors += evaluated as f64 / rows as f64;
        }
        let n = evaluated_q as f64;
        eprintln!(
            "corpus eval dims={dims} queries={evaluated_q} NDCG@10 full={:.3} @128={:.3} @256={:.3} survival128@100={:.3} bounded_survivor_frac={:.4}",
            ndcg_full / n,
            ndcg_prefix[0] / n,
            ndcg_prefix[1] / n,
            survival_128 / n,
            bounded_survivors / n
        );
        assert!(survival_128 / n > 0.80, "prefix-128 survival too low");
        assert!(ndcg_prefix[0] / n > 0.50, "prefix-128 NDCG too low");
    }

    #[test]
    fn cascade_pruning_fires_near_full_prefix() {
        // With a near-full prefix the suffix bound is tight: after the
        // identical first row is scored, every other row's UB is below
        // the top-1 threshold and must be pruned without exact scoring.
        let dims = 512;
        let rows = 50;
        let query = pseudo_random_unit(dims, 777);
        let mut corpus = Vec::new();
        let mut norms = Vec::new();
        corpus.extend_from_slice(&query);
        norms.push(1.0f32);
        for i in 1..rows {
            let v = pseudo_random_unit(dims, 3000 + i as u64);
            norms.push(1.0f32);
            corpus.extend_from_slice(&v);
        }
        for prefix in [448usize, 512] {
            let (got, evaluated) = cascade_topk_dot(
                &corpus,
                dims,
                &norms,
                &query,
                prefix,
                1,
                CascadeMode::ExactBounded,
            )
            .unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].0, 0, "prefix={prefix}");
            assert!((got[0].1 - 1.0).abs() < 1e-6, "prefix={prefix}");
            assert_eq!(
                evaluated, 1,
                "prefix={prefix}: bound must prune all other rows"
            );
        }
        // Duplicated rows: equal exact scores resolve by ascending index.
        let dup = pseudo_random_unit(dims, 4242);
        let mut corpus2 = Vec::new();
        let mut norms2 = Vec::new();
        for _ in 0..3 {
            corpus2.extend_from_slice(&dup);
            norms2.push(1.0f32);
        }
        for i in 0..10 {
            corpus2.extend_from_slice(&pseudo_random_unit(dims, 8000 + i));
            norms2.push(1.0f32);
        }
        let (got, _) = cascade_topk_dot(
            &corpus2,
            dims,
            &norms2,
            &dup,
            dims,
            3,
            CascadeMode::ExactBounded,
        )
        .unwrap();
        assert_eq!(
            got.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn cascade_validation_edges() {
        assert!(matches!(
            cascade_topk_dot(&[], 0, &[], &[], 1, 1, CascadeMode::ExactBounded),
            Err(MatryoshkaError::DimensionMismatch)
        ));
        let corpus = pseudo_random_unit(16, 5);
        let norms = vec![f32::NAN];
        assert!(matches!(
            cascade_topk_dot(
                &corpus,
                16,
                &norms,
                &corpus,
                8,
                1,
                CascadeMode::ExactBounded
            ),
            Err(MatryoshkaError::InvalidNorm)
        ));
        let norms = vec![1.0f32];
        let (got, evaluated) = cascade_topk_dot(
            &corpus,
            16,
            &norms,
            &corpus,
            8,
            0,
            CascadeMode::ExactBounded,
        )
        .unwrap();
        assert!(got.is_empty());
        assert_eq!(evaluated, 0);
        let (got, _) = cascade_topk_dot(
            &corpus,
            16,
            &norms,
            &corpus,
            8,
            100,
            CascadeMode::ExactBounded,
        )
        .unwrap();
        assert_eq!(got.len(), 1, "topk > rows returns all rows");
    }

    #[test]
    fn cascade_approx_and_errors() {
        let dims = 32;
        let corpus: Vec<f32> = (0..10)
            .flat_map(|i| pseudo_random_unit(dims, 42 + i))
            .collect();
        let norms = vec![1.0f32; 10];
        let query = pseudo_random_unit(dims, 3);
        let (top, _) = cascade_topk_dot(
            &corpus,
            dims,
            &norms,
            &query,
            16,
            5,
            CascadeMode::ApproxTopN(8),
        )
        .unwrap();
        assert_eq!(top.len(), 5);
        assert!(matches!(
            cascade_topk_dot(
                &corpus,
                dims,
                &norms,
                &query,
                0,
                5,
                CascadeMode::ExactBounded
            ),
            Err(MatryoshkaError::InvalidPrefix)
        ));
        assert!(matches!(
            cascade_topk_dot(
                &corpus,
                dims,
                &norms,
                &query[..8],
                16,
                5,
                CascadeMode::ExactBounded
            ),
            Err(MatryoshkaError::DimensionMismatch)
        ));
    }
}
