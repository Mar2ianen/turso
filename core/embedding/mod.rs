//! Storage-independent embedding provider API.
//!
//! A provider turns texts into dense float vectors with one aligned
//! result per input. This module defines the provider trait, batching /
//! cancellation / backpressure limits, output validation, and a
//! content-addressed cache. It deliberately has no dependency on
//! storage, the VDBE, or any ML/network runtime: providers are supplied
//! by the host application (local inference or a remote service), and
//! core stays a synchronous step machine, so the core trait is
//! synchronous. An async shape is provided for bindings layers that own
//! an event loop.
//!
//! Deferred integration (not in this slice): registering a provider on
//! a connection, capturing texts inside write transactions, and making
//! vectors searchable only after generation plus a later commit
//! publishes them. Until then, callers feed `Vec<f32>` results into the
//! existing vector constructors themselves; text is visible at commit,
//! an embedding is searchable only once its vector row is written.

pub mod cache;

use crate::sync::Arc;
use crate::vector::vector_types::VectorType;
use cache::{ContentKey, EmbeddingCache};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug)]
pub struct EmbeddingModelInfo {
    pub model_id: String,
    pub model_version: String,
    pub dims: usize,
    pub vector_type: VectorType,
    /// Provider contract: outputs are L2-normalized.
    pub normalize: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmbeddingInputKind {
    Document,
    Query,
}

/// Cooperative cancellation flag shared with a provider call.
#[derive(Clone, Debug, Default)]
pub struct EmbeddingCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl EmbeddingCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Debug)]
pub struct EmbeddingLimits {
    /// Max texts per provider call. `0` degenerates to singleton chunks.
    pub max_batch_items: usize,
    /// Max total UTF-8 bytes per provider call. A single text larger
    /// than this is still sent as its own oversized chunk (progress
    /// over strictness); it is not rejected.
    pub max_batch_bytes: usize,
    /// Max raw input count per `embed` call (duplicates and cache hits
    /// included). Exceeding it is a top-level `Backpressure` error.
    pub max_in_flight: usize,
}

impl Default for EmbeddingLimits {
    fn default() -> Self {
        Self {
            max_batch_items: 32,
            max_batch_bytes: 1_048_576,
            max_in_flight: 4096,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum EmbeddingError {
    Cancelled,
    Backpressure,
    Provider(String),
    DimensionMismatch { expected: usize, got: usize },
    NonFiniteOutput,
    NormMismatch { norm: f32 },
    CountMismatch { expected: usize, got: usize },
}

impl std::fmt::Display for EmbeddingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "embedding cancelled"),
            Self::Backpressure => write!(f, "embedding backpressure limit exceeded"),
            Self::Provider(msg) => write!(f, "embedding provider error: {msg}"),
            Self::DimensionMismatch { expected, got } => {
                write!(
                    f,
                    "embedding dimension mismatch: expected {expected}, got {got}"
                )
            }
            Self::NonFiniteOutput => write!(f, "embedding output is not finite"),
            Self::NormMismatch { norm } => write!(f, "embedding norm {norm} is not near 1"),
            Self::CountMismatch { expected, got } => {
                write!(
                    f,
                    "embedding count mismatch: expected {expected}, got {got}"
                )
            }
        }
    }
}

impl std::error::Error for EmbeddingError {}

pub type EmbeddingResult<T> = Result<T, EmbeddingError>;
pub type EmbeddingBatchResult = Result<Vec<Result<Vec<f32>, EmbeddingError>>, EmbeddingError>;
pub type EmbeddingOutputs = Vec<Result<Arc<Vec<f32>>, EmbeddingError>>;
type ItemResults = Vec<Option<Result<Arc<Vec<f32>>, EmbeddingError>>>;

/// Synchronous provider. Implementations must return one aligned result
/// per input text, or a top-level error for the whole batch. They must
/// check `cancel` cooperatively between items.
pub trait EmbeddingProvider: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;
    fn embed_batch(
        &self,
        texts: &[&str],
        kind: EmbeddingInputKind,
        cancel: &EmbeddingCancelToken,
    ) -> EmbeddingBatchResult;
}

/// Async shape for bindings layers that own an executor. Core never
/// drives futures; a future VDBE integration would bridge Pending to
/// the completion machinery. The future is `'static`: implementations
/// must own (clone) their inputs rather than borrow the call slice.
pub type EmbeddingFuture = Pin<Box<dyn Future<Output = EmbeddingBatchResult> + Send>>;

pub trait EmbeddingAsyncProvider: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;
    fn embed_batch_async<'a>(
        &'a self,
        texts: &'a [&'a str],
        kind: EmbeddingInputKind,
        cancel: EmbeddingCancelToken,
    ) -> EmbeddingFuture;
}

/// Validating, caching, chunking wrapper around an [EmbeddingProvider].
pub struct EmbeddingEngine<P: EmbeddingProvider> {
    provider: P,
    limits: EmbeddingLimits,
    cache: Arc<EmbeddingCache>,
}

impl<P: EmbeddingProvider> EmbeddingEngine<P> {
    pub fn new(provider: P, limits: EmbeddingLimits, cache: Arc<EmbeddingCache>) -> Self {
        Self {
            provider,
            limits,
            cache,
        }
    }

    pub fn info(&self) -> &EmbeddingModelInfo {
        self.provider.info()
    }

    /// Embed all texts with aligned per-item results. Top-level `Err`
    /// is reserved for backpressure; per-item failures (including
    /// cancellation) are reported in-band and never cached.
    ///
    /// Cancellation is checked at chunk boundaries: cache hits are
    /// returned even when the token is already cancelled, and items a
    /// provider returns `Ok` for after cancellation are validated and
    /// cached normally (the engine cannot retract a synchronous call).
    /// A provider top-level error or count mismatch fails only its own
    /// chunk; later chunks still run.
    pub fn embed(
        &self,
        texts: &[&str],
        kind: EmbeddingInputKind,
        cancel: &EmbeddingCancelToken,
    ) -> EmbeddingResult<EmbeddingOutputs> {
        if texts.len() > self.limits.max_in_flight {
            return Err(EmbeddingError::Backpressure);
        }
        let info = self.provider.info().clone();
        let mut results: ItemResults = vec![None; texts.len()];
        // Unique misses in first-seen order: (text index list, text).
        let mut pending: Vec<(Vec<usize>, &str)> = Vec::new();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for (idx, text) in texts.iter().enumerate() {
            let key = ContentKey::new(&info, kind, text);
            if let Some(hit) = self.cache.get(&key) {
                results[idx] = Some(Ok(hit));
                continue;
            }
            match seen.get(text) {
                Some(&pending_idx) => pending[pending_idx].0.push(idx),
                None => {
                    seen.insert(text, pending.len());
                    pending.push((vec![idx], text));
                }
            }
        }

        let mut chunk: Vec<(Vec<usize>, &str)> = Vec::new();
        let mut chunk_bytes = 0usize;
        let flush = |chunk: &mut Vec<(Vec<usize>, &str)>,
                     chunk_bytes: &mut usize,
                     results: &mut ItemResults|
         -> EmbeddingResult<()> {
            if chunk.is_empty() {
                return Ok(());
            }
            if cancel.is_cancelled() {
                for (indices, _) in chunk.drain(..) {
                    for idx in indices {
                        results[idx] = Some(Err(EmbeddingError::Cancelled));
                    }
                }
                *chunk_bytes = 0;
                return Ok(());
            }
            let chunk_texts: Vec<&str> = chunk.iter().map(|(_, t)| *t).collect();
            let batch = self.provider.embed_batch(&chunk_texts, kind, cancel);
            let batch = match batch {
                Ok(batch) => {
                    if batch.len() != chunk.len() {
                        let err = EmbeddingError::CountMismatch {
                            expected: chunk.len(),
                            got: batch.len(),
                        };
                        for (indices, _) in chunk.drain(..) {
                            for idx in indices {
                                results[idx] = Some(Err(err.clone()));
                            }
                        }
                        *chunk_bytes = 0;
                        return Ok(());
                    }
                    batch
                }
                Err(top) => {
                    for (indices, _) in chunk.drain(..) {
                        for idx in indices {
                            results[idx] = Some(Err(top.clone()));
                        }
                    }
                    *chunk_bytes = 0;
                    return Ok(());
                }
            };
            for ((indices, text), item) in chunk.drain(..).zip(batch) {
                let validated = validate_item(&info, item);
                if let Ok(vector) = &validated {
                    let key = ContentKey::new(&info, kind, text);
                    self.cache.insert(key, vector.clone());
                }
                for idx in indices {
                    results[idx] = Some(validated.clone());
                }
            }
            *chunk_bytes = 0;
            Ok(())
        };

        for entry in pending {
            let text_bytes = entry.1.len();
            if !chunk.is_empty()
                && (chunk.len() >= self.limits.max_batch_items
                    || chunk_bytes + text_bytes > self.limits.max_batch_bytes)
            {
                flush(&mut chunk, &mut chunk_bytes, &mut results)?;
            }
            chunk_bytes += text_bytes;
            chunk.push(entry);
        }
        flush(&mut chunk, &mut chunk_bytes, &mut results)?;

        Ok(results
            .into_iter()
            .map(|r| r.expect("every input has an aligned result"))
            .collect())
    }
}

fn validate_item(
    info: &EmbeddingModelInfo,
    item: Result<Vec<f32>, EmbeddingError>,
) -> Result<Arc<Vec<f32>>, EmbeddingError> {
    let vector = item?;
    if vector.len() != info.dims {
        return Err(EmbeddingError::DimensionMismatch {
            expected: info.dims,
            got: vector.len(),
        });
    }
    if vector.iter().any(|x| !x.is_finite()) {
        return Err(EmbeddingError::NonFiniteOutput);
    }
    if info.normalize {
        let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        if (norm - 1.0).abs() > 1e-3 {
            return Err(EmbeddingError::NormMismatch { norm });
        }
    }
    Ok(Arc::new(vector))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Mutex;
    use std_hash::hash_text;

    fn mock_info(version: &str) -> EmbeddingModelInfo {
        EmbeddingModelInfo {
            model_id: "mock/model".to_owned(),
            model_version: version.to_owned(),
            dims: 8,
            vector_type: VectorType::Float32Dense,
            normalize: true,
        }
    }

    struct MockProvider {
        info: EmbeddingModelInfo,
        fail_texts: Mutex<std::collections::HashSet<String>>,
        wrong_dims_texts: Mutex<std::collections::HashSet<String>>,
        nan_texts: Mutex<std::collections::HashSet<String>>,
        scale_texts: Mutex<std::collections::HashSet<String>>,
        top_error: Mutex<bool>,
        count_mismatch: Mutex<bool>,
        calls: Mutex<usize>,
        call_sizes: Mutex<Vec<usize>>,
    }

    impl MockProvider {
        fn new(version: &str) -> Self {
            Self::with_normalize(version, true)
        }

        fn with_normalize(version: &str, normalize: bool) -> Self {
            let mut info = mock_info(version);
            info.normalize = normalize;
            Self {
                info,
                fail_texts: Mutex::new(Default::default()),
                wrong_dims_texts: Mutex::new(Default::default()),
                nan_texts: Mutex::new(Default::default()),
                scale_texts: Mutex::new(Default::default()),
                top_error: Mutex::new(false),
                count_mismatch: Mutex::new(false),
                calls: Mutex::new(0),
                call_sizes: Mutex::new(Vec::new()),
            }
        }

        fn vector_for(&self, text: &str) -> Vec<f32> {
            let mut state = hash_text(text);
            let mut v: Vec<f32> = (0..self.info.dims)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
                })
                .collect();
            if self.info.normalize {
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    v.iter_mut().for_each(|x| *x /= norm);
                }
            }
            v
        }
    }

    impl EmbeddingProvider for MockProvider {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn embed_batch(
            &self,
            texts: &[&str],
            _kind: EmbeddingInputKind,
            cancel: &EmbeddingCancelToken,
        ) -> EmbeddingBatchResult {
            *self.calls.lock() += 1;
            self.call_sizes.lock().push(texts.len());
            if *self.top_error.lock() {
                return Err(EmbeddingError::Provider("mock top-level failure".into()));
            }
            if *self.count_mismatch.lock() && !texts.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for text in texts {
                if cancel.is_cancelled() {
                    out.push(Err(EmbeddingError::Cancelled));
                } else if self.fail_texts.lock().contains(*text) {
                    out.push(Err(EmbeddingError::Provider("mock failure".into())));
                } else if self.wrong_dims_texts.lock().contains(*text) {
                    out.push(Ok(vec![0.0; self.info.dims + 1]));
                } else if self.nan_texts.lock().contains(*text) {
                    let mut v = self.vector_for(text);
                    v[0] = f32::NAN;
                    out.push(Ok(v));
                } else if self.scale_texts.lock().contains(*text) {
                    let mut v = self.vector_for(text);
                    v.iter_mut().for_each(|x| *x *= 2.0);
                    out.push(Ok(v));
                } else {
                    out.push(Ok(self.vector_for(text)));
                }
            }
            Ok(out)
        }
    }

    fn engine(provider: MockProvider) -> EmbeddingEngine<MockProvider> {
        EmbeddingEngine::new(
            provider,
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        )
    }

    #[test]
    fn order_dedup_cache_and_chunking() {
        let engine = engine(MockProvider::new("v1"));
        let cancel = EmbeddingCancelToken::new();
        let texts = ["alpha", "beta", "alpha", "gamma"];
        let results = engine
            .embed(&texts, EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results.iter().all(|r| r.is_ok()));
        assert_eq!(results[0].as_ref().unwrap(), results[2].as_ref().unwrap());
        assert_eq!(*engine.provider.calls.lock(), 1);
        assert_eq!(*engine.provider.call_sizes.lock(), vec![3]);
        // Second batch fully cached.
        let again = engine
            .embed(&texts, EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(again.iter().all(|r| r.is_ok()));
        assert_eq!(*engine.provider.calls.lock(), 1);
        // Query kind is a separate cache entry.
        let _ = engine
            .embed(&texts, EmbeddingInputKind::Query, &cancel)
            .unwrap();
        assert_eq!(*engine.provider.calls.lock(), 2);
        // Chunking respects max_batch_items.
        let engine2 = EmbeddingEngine::new(
            MockProvider::new("v1"),
            EmbeddingLimits {
                max_batch_items: 2,
                ..Default::default()
            },
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let many: Vec<String> = (0..7).map(|i| format!("t{i}")).collect();
        let refs: Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        let _ = engine2
            .embed(&refs, EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(engine2.provider.call_sizes.lock().iter().all(|n| *n <= 2));
    }

    #[test]
    fn validation_failures_not_cached_and_retry_succeeds() {
        let provider = MockProvider::new("v1");
        provider.fail_texts.lock().insert("bad".into());
        provider.wrong_dims_texts.lock().insert("wide".into());
        provider.nan_texts.lock().insert("nan".into());
        let engine = EmbeddingEngine::new(
            provider,
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let cancel = EmbeddingCancelToken::new();
        let results = engine
            .embed(
                &["bad", "wide", "nan", "ok"],
                EmbeddingInputKind::Document,
                &cancel,
            )
            .unwrap();
        assert!(matches!(results[0], Err(EmbeddingError::Provider(_))));
        assert!(matches!(
            results[1],
            Err(EmbeddingError::DimensionMismatch { .. })
        ));
        assert!(matches!(results[2], Err(EmbeddingError::NonFiniteOutput)));
        assert!(results[3].is_ok());
        assert_eq!(engine.cache.len(), 1, "only the valid item is cached");
        engine.provider.fail_texts.lock().remove("bad");
        let retry = engine
            .embed(&["bad"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(retry[0].is_ok());
    }

    #[test]
    fn cancel_and_backpressure() {
        let engine = engine(MockProvider::new("v1"));
        let cancel = EmbeddingCancelToken::new();
        cancel.cancel();
        let results = engine
            .embed(&["a", "b"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results
            .iter()
            .all(|r| matches!(r, Err(EmbeddingError::Cancelled))));
        assert_eq!(*engine.provider.calls.lock(), 0);
        let limited = EmbeddingEngine::new(
            MockProvider::new("v1"),
            EmbeddingLimits {
                max_in_flight: 2,
                ..Default::default()
            },
            Arc::new(EmbeddingCache::new(16, 1_000_000)),
        );
        assert_eq!(
            limited
                .embed(&["a", "b", "c"], EmbeddingInputKind::Document, &cancel)
                .unwrap_err(),
            EmbeddingError::Backpressure
        );
    }

    #[test]
    fn model_version_bump_misses_shared_cache() {
        let cache = Arc::new(EmbeddingCache::new(1024, 1_000_000));
        let cancel = EmbeddingCancelToken::new();
        let e1 = EmbeddingEngine::new(
            MockProvider::new("v1"),
            EmbeddingLimits::default(),
            cache.clone(),
        );
        let _ = e1
            .embed(&["x"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        let e2 = EmbeddingEngine::new(MockProvider::new("v2"), EmbeddingLimits::default(), cache);
        let _ = e2
            .embed(&["x"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert_eq!(*e2.provider.calls.lock(), 1, "v2 must miss v1 entries");
    }

    #[test]
    fn top_level_error_and_count_mismatch_fail_chunk_only() {
        let mut provider = MockProvider::new("v1");
        *provider.top_error.lock() = true;
        let engine = EmbeddingEngine::new(
            provider,
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let cancel = EmbeddingCancelToken::new();
        let results = engine
            .embed(&["a", "b"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results
            .iter()
            .all(|r| matches!(r, Err(EmbeddingError::Provider(_)))));
        assert_eq!(engine.cache.len(), 0);
        *engine.provider.top_error.lock() = false;
        let retry = engine
            .embed(&["a"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(retry[0].is_ok(), "top-level failures are not cached");

        let mut provider = MockProvider::new("v1");
        *provider.count_mismatch.lock() = true;
        let engine = EmbeddingEngine::new(
            provider,
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let results = engine
            .embed(&["a", "b"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results
            .iter()
            .all(|r| matches!(r, Err(EmbeddingError::CountMismatch { .. }))));
        assert_eq!(engine.cache.len(), 0);
    }

    #[test]
    fn byte_chunking_empty_input_and_oversized_text() {
        let engine = EmbeddingEngine::new(
            MockProvider::new("v1"),
            EmbeddingLimits {
                max_batch_bytes: 10,
                ..Default::default()
            },
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let cancel = EmbeddingCancelToken::new();
        let results = engine
            .embed(
                &["aaaa", "bbbb", "cccc"],
                EmbeddingInputKind::Document,
                &cancel,
            )
            .unwrap();
        assert!(results.iter().all(|r| r.is_ok()));
        assert_eq!(*engine.provider.call_sizes.lock(), vec![2, 1]);
        let empty = engine
            .embed(&[], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(empty.is_empty());
        let big = "x".repeat(50);
        let results = engine
            .embed(&[&big], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results[0].is_ok(), "oversized singleton still processed");
    }

    #[test]
    fn norm_validation_and_unnormalized_provider() {
        let mut provider = MockProvider::new("v1");
        provider.scale_texts.lock().insert("loud".into());
        let engine = EmbeddingEngine::new(
            provider,
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let cancel = EmbeddingCancelToken::new();
        let results = engine
            .embed(&["loud"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(matches!(
            results[0],
            Err(EmbeddingError::NormMismatch { .. })
        ));
        // Tolerance band: |norm-1| <= 1e-3 passes, beyond fails.
        let info = mock_info("v1");
        let near = {
            let mut v = vec![0.0f32; 8];
            v[0] = 0.9995;
            v
        };
        assert!(validate_item(&info, Ok(near)).is_ok());
        let far = {
            let mut v = vec![0.0f32; 8];
            v[0] = 0.998;
            v
        };
        assert!(matches!(
            validate_item(&info, Ok(far)),
            Err(EmbeddingError::NormMismatch { .. })
        ));
        // Unnormalized providers skip the norm check entirely.
        let engine = EmbeddingEngine::new(
            MockProvider::with_normalize("v1", false),
            EmbeddingLimits::default(),
            Arc::new(EmbeddingCache::new(1024, 1_000_000)),
        );
        let results = engine
            .embed(&["anything"], EmbeddingInputKind::Document, &cancel)
            .unwrap();
        assert!(results[0].is_ok());
    }

    #[test]
    fn async_shape_wraps_sync_mock() {
        struct AsyncMock(Arc<MockProvider>);
        impl EmbeddingAsyncProvider for AsyncMock {
            fn info(&self) -> &EmbeddingModelInfo {
                self.0.info()
            }
            fn embed_batch_async<'a>(
                &'a self,
                texts: &'a [&'a str],
                kind: EmbeddingInputKind,
                cancel: EmbeddingCancelToken,
            ) -> EmbeddingFuture {
                let owned: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
                let provider = self.0.clone();
                Box::pin(async move {
                    let refs: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
                    provider.embed_batch(&refs, kind, &cancel)
                })
            }
        }
        let mock = AsyncMock(Arc::new(MockProvider::new("v1")));
        let cancel = EmbeddingCancelToken::new();
        let fut = mock.embed_batch_async(&["a"], EmbeddingInputKind::Query, cancel);
        let out = futures_lite_block_on(fut);
        assert!(out.unwrap()[0].is_ok());
    }

    fn futures_lite_block_on<F: Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll};
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = Box::pin(fut);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    mod std_hash {
        pub(crate) fn hash_text(text: &str) -> u64 {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            for b in text.bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            h
        }
    }
}
