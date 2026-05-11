//! Filesystem [`BlobStore`] for cassettes.
//!
//! Each cassette is `{root}/{key}` where `key` is the full storage path
//! the plugin chose (e.g. `default/test_chat/welcome/1.json`). Slashes
//! in the key are treated as directory separators; the store creates
//! intermediate directories on `put`. Metadata lives in a sibling
//! `.meta.json` next to the cassette file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use nanogateway_plugin::{Blob, BlobError, BlobStore};
use thiserror::Error;
use tokio::fs;
use tokio::io::{self, AsyncWriteExt};

#[derive(Debug, Error)]
pub enum FileSystemError {
    #[error("invalid root path: {0}")]
    InvalidRoot(String),
}

/// On-disk [`BlobStore`].
#[derive(Clone)]
pub struct FileSystemBlobStore {
    root: Arc<PathBuf>,
}

impl FileSystemBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, FileSystemError> {
        let root: PathBuf = root.into();
        if root.as_os_str().is_empty() {
            return Err(FileSystemError::InvalidRoot("root path is empty".into()));
        }
        Ok(Self {
            root: Arc::new(root),
        })
    }

    fn cassette_path(&self, key: &str) -> PathBuf {
        let mut p = (*self.root).clone();
        for seg in key.split('/') {
            if seg.is_empty() {
                continue;
            }
            p.push(seg);
        }
        p
    }

    fn metadata_path(&self, key: &str) -> PathBuf {
        let cassette = self.cassette_path(key);
        let file_name = cassette
            .file_name()
            .map(|f| {
                let mut s = f.to_os_string();
                s.push(".meta.json");
                s
            })
            .unwrap_or_else(|| std::ffi::OsString::from(".meta.json"));
        cassette.with_file_name(file_name)
    }

    async fn ensure_parent(path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        Ok(())
    }
}

fn io_to_blob_err(err: io::Error) -> BlobError {
    match err.kind() {
        io::ErrorKind::TimedOut => BlobError::Timeout,
        io::ErrorKind::NotFound => BlobError::Backend("not found".into()),
        _ => BlobError::Backend(err.to_string()),
    }
}

#[async_trait]
impl BlobStore for FileSystemBlobStore {
    async fn put(
        &self,
        key: &str,
        bytes: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<(), BlobError> {
        let cassette_path = self.cassette_path(key);
        Self::ensure_parent(&cassette_path)
            .await
            .map_err(io_to_blob_err)?;
        fs::write(&cassette_path, &bytes)
            .await
            .map_err(io_to_blob_err)?;
        if !metadata.is_empty() {
            let metadata_bytes = serde_json::to_vec_pretty(&metadata)
                .map_err(|e| BlobError::Backend(e.to_string()))?;
            fs::write(self.metadata_path(key), metadata_bytes)
                .await
                .map_err(io_to_blob_err)?;
        }
        Ok(())
    }

    async fn put_if_absent(
        &self,
        key: &str,
        bytes: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<bool, BlobError> {
        let cassette_path = self.cassette_path(key);
        Self::ensure_parent(&cassette_path)
            .await
            .map_err(io_to_blob_err)?;
        // `create_new = true` errors with AlreadyExists if the file is
        // already there — atomic from the FS's perspective on POSIX and
        // Windows.
        let result = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cassette_path)
            .await;
        let mut file = match result {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(io_to_blob_err(e)),
        };
        file.write_all(&bytes).await.map_err(io_to_blob_err)?;
        file.flush().await.map_err(io_to_blob_err)?;
        if !metadata.is_empty() {
            let metadata_bytes = serde_json::to_vec_pretty(&metadata)
                .map_err(|e| BlobError::Backend(e.to_string()))?;
            fs::write(self.metadata_path(key), metadata_bytes)
                .await
                .map_err(io_to_blob_err)?;
        }
        Ok(true)
    }

    async fn get(&self, key: &str) -> Result<Option<Blob>, BlobError> {
        let path = self.cassette_path(key);
        let bytes = match fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_to_blob_err(e)),
        };
        let metadata = match fs::read(self.metadata_path(key)).await {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| BlobError::Backend(format!("metadata parse: {e}")))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(io_to_blob_err(e)),
        };
        Ok(Some(Blob {
            bytes: Bytes::from(bytes),
            metadata,
        }))
    }

    async fn delete(&self, key: &str) -> Result<(), BlobError> {
        let cassette_path = self.cassette_path(key);
        match fs::remove_file(&cassette_path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_to_blob_err(e)),
        }
        let _ = fs::remove_file(self.metadata_path(key)).await;
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, BlobError> {
        let prefix_path = self.cassette_path(prefix);
        // If prefix points at a directory, walk it. Otherwise prefix is
        // a filename-like prefix; walk the parent and filter.
        let (walk_root, name_prefix) = if prefix.ends_with('/') {
            (prefix_path, "")
        } else {
            // Treat prefix as a directory anyway — that's how cassette
            // run-id paths look (`run-id/cassette/`).
            (prefix_path, "")
        };
        let mut out = Vec::new();
        let mut stack = vec![walk_root.clone()];
        while let Some(dir) = stack.pop() {
            let mut entries = match fs::read_dir(&dir).await {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_to_blob_err(e)),
            };
            while let Some(entry) = entries.next_entry().await.map_err(io_to_blob_err)? {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|f| !f.ends_with(".meta.json"))
                    && let Ok(rel) = path.strip_prefix(self.root.as_path())
                {
                    let key = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    if key.starts_with(name_prefix) {
                        out.push(key);
                    }
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn name(&self) -> &'static str {
        "file_system_blob"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> (FileSystemBlobStore, TempDir) {
        let tmp = TempDir::new().expect("tempdir");
        let store = FileSystemBlobStore::new(tmp.path()).expect("store");
        (store, tmp)
    }

    #[tokio::test]
    async fn put_get_round_trip_with_nested_key() {
        let (store, _tmp) = store();
        let mut meta = HashMap::new();
        meta.insert("provider".to_owned(), "openai".to_owned());
        store
            .put(
                "default/test_chat/welcome/1.json",
                Bytes::from_static(b"{}"),
                meta.clone(),
            )
            .await
            .unwrap();
        let got = store
            .get("default/test_chat/welcome/1.json")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&got.bytes[..], b"{}");
        assert_eq!(got.metadata, meta);
    }

    #[tokio::test]
    async fn put_if_absent_loses_against_existing() {
        let (store, _tmp) = store();
        store
            .put("k/c.json", Bytes::from_static(b"first"), HashMap::new())
            .await
            .unwrap();
        let won = store
            .put_if_absent("k/c.json", Bytes::from_static(b"second"), HashMap::new())
            .await
            .unwrap();
        assert!(!won);
        let got = store.get("k/c.json").await.unwrap().unwrap();
        assert_eq!(&got.bytes[..], b"first");
    }

    #[tokio::test]
    async fn list_walks_nested_dirs() {
        let (store, _tmp) = store();
        for k in ["run-1/a/1.json", "run-1/b/1.json", "run-2/c/1.json"] {
            store
                .put(k, Bytes::from_static(b""), HashMap::new())
                .await
                .unwrap();
        }
        let keys = store.list("run-1/").await.unwrap();
        assert_eq!(
            keys,
            vec!["run-1/a/1.json".to_owned(), "run-1/b/1.json".to_owned()]
        );
    }

    #[tokio::test]
    async fn missing_key_returns_none() {
        let (store, _tmp) = store();
        assert!(store.get("nothing/here.json").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_removes_cassette_and_meta() {
        let (store, _tmp) = store();
        let mut meta = HashMap::new();
        meta.insert("x".to_owned(), "y".to_owned());
        store
            .put("k/c.json", Bytes::from_static(b"d"), meta)
            .await
            .unwrap();
        store.delete("k/c.json").await.unwrap();
        assert!(store.get("k/c.json").await.unwrap().is_none());
    }
}
