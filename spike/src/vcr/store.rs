//! FixtureStore — opaque storage for cassettes.
//!
//! Per `design/vcr-plugin.md` §3: distinct from any KV / counter store. Two
//! impls ship in the spike — `MemoryFixtureStore` (tests / default) and
//! `FileFixtureStore` (developer flow: cassettes commit to git).
//!
//! S3 / R2 / GCS impls are deferred to follow-on work per the design.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::RwLock;

use super::cassette::{Cassette, CassetteKey};

#[async_trait]
pub trait FixtureStore: Send + Sync {
    fn name(&self) -> &'static str;
    async fn put(&self, cassette: Cassette) -> Result<()>;
    async fn get(&self, key: &CassetteKey) -> Result<Option<Cassette>>;
}

/// A concrete, `Any`-able handle to the shared cassette/cache store, so it can
/// live in the typed `Services` registry (FINDING F19) — `dyn FixtureStore`
/// isn't `Any`, but this newtype is. The VCR/cache plugins fetch it by type.
#[derive(Clone)]
pub struct FixtureStoreHandle(pub Arc<dyn FixtureStore>);

/// In-memory store — for tests, ephemeral runs, default when no FS root is
/// configured.
#[derive(Default, Clone)]
pub struct MemoryFixtureStore {
    inner: Arc<RwLock<HashMap<CassetteKey, Cassette>>>,
}

#[async_trait]
impl FixtureStore for MemoryFixtureStore {
    fn name(&self) -> &'static str { "memory" }

    async fn put(&self, cassette: Cassette) -> Result<()> {
        self.inner.write().await.insert(cassette.key.clone(), cassette);
        Ok(())
    }

    async fn get(&self, key: &CassetteKey) -> Result<Option<Cassette>> {
        Ok(self.inner.read().await.get(key).cloned())
    }
}

/// Filesystem-backed store. Cassette JSON at `{root}/{key}.json`. Slashes in
/// the key become directory separators — `bigcorp/my-call.json` → file at
/// `{root}/bigcorp/my-call.json`. Mirrors `vcr-plugin.md` §3.
#[derive(Clone)]
pub struct FileFixtureStore {
    root: PathBuf,
}

impl FileFixtureStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path_for(&self, key: &CassetteKey) -> PathBuf {
        self.root.join(format!("{}.json", key.as_str()))
    }
}

#[async_trait]
impl FixtureStore for FileFixtureStore {
    fn name(&self) -> &'static str { "file" }

    async fn put(&self, cassette: Cassette) -> Result<()> {
        let path = self.path_for(&cassette.key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(&cassette)?;
        tokio::fs::write(&path, json)
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    async fn get(&self, key: &CassetteKey) -> Result<Option<Cassette>> {
        let path = self.path_for(key);
        match tokio::fs::read_to_string(&path).await {
            Ok(json) => {
                let cassette: Cassette = serde_json::from_str(&json)
                    .with_context(|| format!("parsing {}", path.display()))?;
                if cassette.schema_version != Cassette::CURRENT_SCHEMA {
                    anyhow::bail!(
                        "cassette {} has schema_version {}, expected {}",
                        path.display(),
                        cassette.schema_version,
                        Cassette::CURRENT_SCHEMA
                    );
                }
                Ok(Some(cassette))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
        }
    }
}
