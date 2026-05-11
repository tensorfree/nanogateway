//! Single-process [`BlobStore`] backed by [`dashmap::DashMap`].
//!
//! For tests and single-pod dev workflows. Real-world deployments use
//! the filesystem (`nanogateway-plugin-vcr`) or S3/R2.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;

use crate::blob::{Blob, BlobError, BlobStore};

#[derive(Clone, Default)]
pub struct InMemoryBlobStore {
    inner: Arc<DashMap<String, Blob>>,
}

impl InMemoryBlobStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
        }
    }
}

#[async_trait]
impl BlobStore for InMemoryBlobStore {
    async fn put(
        &self,
        key: &str,
        bytes: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<(), BlobError> {
        self.inner.insert(key.to_owned(), Blob { bytes, metadata });
        Ok(())
    }

    async fn put_if_absent(
        &self,
        key: &str,
        bytes: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<bool, BlobError> {
        // DashMap's `entry` API gives us check-and-insert in one
        // critical section — race-free against other writers.
        use dashmap::mapref::entry::Entry;
        match self.inner.entry(key.to_owned()) {
            Entry::Occupied(_) => Ok(false),
            Entry::Vacant(v) => {
                v.insert(Blob { bytes, metadata });
                Ok(true)
            }
        }
    }

    async fn get(&self, key: &str) -> Result<Option<Blob>, BlobError> {
        Ok(self.inner.get(key).map(|b| b.value().clone()))
    }

    async fn delete(&self, key: &str) -> Result<(), BlobError> {
        self.inner.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, BlobError> {
        let mut out: Vec<String> = self
            .inner
            .iter()
            .filter_map(|kv| {
                let k = kv.key();
                if k.starts_with(prefix) {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        out.sort();
        Ok(out)
    }

    fn name(&self) -> &'static str {
        "in_memory_blob"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn put_get_round_trip() {
        let store = InMemoryBlobStore::new();
        let bytes = Bytes::from_static(b"hello");
        let mut meta = HashMap::new();
        meta.insert("content-type".to_owned(), "text/plain".to_owned());
        store.put("k", bytes.clone(), meta.clone()).await.unwrap();
        let got = store.get("k").await.unwrap().unwrap();
        assert_eq!(got.bytes, bytes);
        assert_eq!(got.metadata, meta);
    }

    #[tokio::test]
    async fn put_if_absent_loses_against_existing() {
        let store = InMemoryBlobStore::new();
        store
            .put("k", Bytes::from_static(b"first"), HashMap::new())
            .await
            .unwrap();
        // Second put_if_absent loses.
        let won = store
            .put_if_absent("k", Bytes::from_static(b"second"), HashMap::new())
            .await
            .unwrap();
        assert!(!won, "put_if_absent should report it lost the race");
        // Original value is preserved.
        let got = store.get("k").await.unwrap().unwrap();
        assert_eq!(got.bytes, Bytes::from_static(b"first"));
    }

    #[tokio::test]
    async fn list_returns_sorted_prefix_keys() {
        let store = InMemoryBlobStore::new();
        for key in ["run-1/a.json", "run-1/b.json", "run-2/c.json"] {
            store
                .put(key, Bytes::from_static(b""), HashMap::new())
                .await
                .unwrap();
        }
        let keys = store.list("run-1/").await.unwrap();
        assert_eq!(
            keys,
            vec!["run-1/a.json".to_owned(), "run-1/b.json".to_owned()]
        );
    }

    /// Race semantics under concurrent writers: only one `put_if_absent`
    /// per key wins. 50 concurrent attempts → exactly one returns
    /// `Ok(true)`.
    #[tokio::test]
    async fn put_if_absent_atomic_under_concurrency() {
        let store = Arc::new(InMemoryBlobStore::new());
        let mut handles = Vec::with_capacity(50);
        for i in 0..50_u32 {
            let store = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                let mut meta = HashMap::new();
                meta.insert("writer".to_owned(), i.to_string());
                store
                    .put_if_absent("k", Bytes::from(format!("writer-{i}")), meta)
                    .await
                    .unwrap()
            }));
        }
        let mut wins = 0;
        for h in handles {
            if h.await.unwrap() {
                wins += 1;
            }
        }
        assert_eq!(wins, 1, "exactly one writer should win, got {wins}");
    }
}
