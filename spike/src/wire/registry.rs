//! Wire Format Registry — `WireFormatId` → adapter lookup.
//!
//! Per targets.md → "Registry over OpenAPI": *"The gateway relies on a strict,
//! internal Wire Format Registry rather than dynamically parsing vendor
//! OpenAPI specs."* The registry is the framework-owned source of truth for
//! which formats the gateway understands.
//!
//! The spike's registry hardcodes three adapters; the real codebase would
//! populate it from config + plugin discovery.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};

use super::format::WireFormatAdapter;
use crate::domain::targets::WireFormatId;

#[derive(Clone, Default)]
pub struct WireFormatRegistry {
    adapters: HashMap<WireFormatId, Arc<dyn WireFormatAdapter>>,
}

impl WireFormatRegistry {
    pub fn new() -> Self { Self::default() }

    pub fn register(&mut self, adapter: Arc<dyn WireFormatAdapter>) {
        self.adapters.insert(adapter.id().clone(), adapter);
    }

    pub fn get(&self, id: &WireFormatId) -> Result<&Arc<dyn WireFormatAdapter>> {
        self.adapters
            .get(id)
            .ok_or_else(|| anyhow!("unregistered wire format: {}", id.0))
    }

    pub fn known(&self) -> impl Iterator<Item = &WireFormatId> { self.adapters.keys() }
}
