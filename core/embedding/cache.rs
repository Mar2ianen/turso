//! Content-addressed in-memory cache for embedding vectors.
//!
//! Keys are exact (model, version, dims, input kind, text): a hash-only
//! key could silently return a wrong vector on collision, so the full
//! text is retained in v1. Failures are never cached. Eviction is LRU
//! by access order, bounded by item count and approximate bytes.

use crate::sync::{Arc, Mutex};
use std::collections::{HashMap, VecDeque};

use super::{EmbeddingInputKind, EmbeddingModelInfo};

/// Exact cache key. Assumption: (model_id, model_version) pin the whole
/// [EmbeddingModelInfo] (dims is also keyed; vector_type/normalize are
/// not, since VectorType is not Eq/Hash — a provider that changes them
/// must bump model_version).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ContentKey {
    model_id: String,
    model_version: String,
    dims: usize,
    kind: EmbeddingInputKind,
    text: String,
}

impl ContentKey {
    pub(crate) fn new(info: &EmbeddingModelInfo, kind: EmbeddingInputKind, text: &str) -> Self {
        Self {
            model_id: info.model_id.clone(),
            model_version: info.model_version.clone(),
            dims: info.dims,
            kind,
            text: text.to_owned(),
        }
    }

    fn approx_bytes(&self, vector: &[f32]) -> usize {
        self.model_id.len()
            + self.model_version.len()
            + self.text.len()
            + std::mem::size_of_val(vector)
    }
}

struct CacheInner {
    map: HashMap<ContentKey, Arc<Vec<f32>>>,
    order: VecDeque<ContentKey>,
    approx_bytes: usize,
}

pub struct EmbeddingCache {
    inner: Mutex<CacheInner>,
    max_items: usize,
    max_bytes: usize,
}

impl EmbeddingCache {
    pub fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                approx_bytes: 0,
            }),
            max_items,
            max_bytes,
        }
    }

    pub(crate) fn get(&self, key: &ContentKey) -> Option<Arc<Vec<f32>>> {
        let mut inner = self.inner.lock();
        let value = inner.map.get(key)?.clone();
        if let Some(pos) = inner.order.iter().position(|k| k == key) {
            let key = inner.order.remove(pos).expect("position checked");
            inner.order.push_back(key);
        }
        Some(value)
    }

    pub(crate) fn insert(&self, key: ContentKey, vector: Arc<Vec<f32>>) {
        let item_bytes = key.approx_bytes(&vector);
        if item_bytes > self.max_bytes {
            return;
        }
        let mut inner = self.inner.lock();
        if let Some(old) = inner.map.insert(key.clone(), vector) {
            inner.approx_bytes = inner.approx_bytes.saturating_sub(key.approx_bytes(&old));
            if let Some(pos) = inner.order.iter().position(|k| k == &key) {
                inner.order.remove(pos);
            }
        }
        inner.approx_bytes = inner.approx_bytes.saturating_add(item_bytes);
        inner.order.push_back(key);
        while inner.map.len() > self.max_items || inner.approx_bytes > self.max_bytes {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.map.remove(&oldest) {
                inner.approx_bytes = inner
                    .approx_bytes
                    .saturating_sub(oldest.approx_bytes(&evicted));
            }
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn approx_bytes(&self) -> usize {
        self.inner.lock().approx_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::vector_types::VectorType;

    fn info(version: &str) -> EmbeddingModelInfo {
        EmbeddingModelInfo {
            model_id: "mock/model".to_owned(),
            model_version: version.to_owned(),
            dims: 4,
            vector_type: VectorType::Float32Dense,
            normalize: true,
        }
    }

    #[test]
    fn lru_evicts_oldest_and_respects_version() {
        let cache = EmbeddingCache::new(2, 1_000_000);
        let v1 = info("v1");
        let vec4 = Arc::new(vec![0.0f32; 4]);
        for text in ["a", "b"] {
            cache.insert(
                ContentKey::new(&v1, EmbeddingInputKind::Document, text),
                vec4.clone(),
            );
        }
        assert!(cache
            .get(&ContentKey::new(&v1, EmbeddingInputKind::Document, "a"))
            .is_some());
        cache.insert(
            ContentKey::new(&v1, EmbeddingInputKind::Document, "c"),
            vec4.clone(),
        );
        assert_eq!(cache.len(), 2);
        assert!(
            cache
                .get(&ContentKey::new(&v1, EmbeddingInputKind::Document, "b"))
                .is_none(),
            "least recently used entry evicted"
        );
        assert!(
            cache
                .get(&ContentKey::new(
                    &info("v2"),
                    EmbeddingInputKind::Document,
                    "a"
                ))
                .is_none(),
            "model version is part of the key"
        );
    }
}
