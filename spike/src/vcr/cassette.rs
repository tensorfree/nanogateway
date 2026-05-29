//! Cassette — one recorded request/response interaction.
//!
//! Mirrors the JSON schema in `design/vcr-plugin.md` §5, adapted to typed
//! `UnifiedCall` + `UnifiedResponse` (the spike's protocol-agnostic shapes).
//! Real impl carries raw HTTP request/response bytes for byte-for-byte fidelity;
//! the spike records at the Unified-domain layer because the spike's dispatch
//! Middlewares operate at that layer.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::domain::auth::TenantId;
use crate::domain::names::{DimensionKey, DimensionValue};
use crate::domain::targets::TargetKey;
use crate::domain::unified::{UnifiedCall, UnifiedResponse};

/// A cassette's storage key. Distinct type from `TargetKey` etc. — they
/// answer different questions.
///
/// Spike key shape: `{tenant}/{label}` per `vcr-plugin.md` §6. Tenant defaults
/// to `default` when not present. Label is required for record (no auto-naming
/// on the write path); replay falls back to the call's hash.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CassetteKey(pub String);

impl CassetteKey {
    /// Key shape `{tenant}/{label}/{run}` (F32). The **run** lets the same call
    /// be recorded many times and replayed deterministically. Both tenant and
    /// run default to `default`.
    pub fn new(tenant: Option<&TenantId>, label: &str, run: &str) -> Self {
        let tenant = tenant.map(|t| t.0.as_str()).unwrap_or("default");
        Self(format!("{}/{}/{}", tenant, label, run))
    }
    pub fn as_str(&self) -> &str { &self.0 }
}

impl std::fmt::Display for CassetteKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

/// One recorded interaction. Stored as JSON on disk; consumed by VCR-replay
/// to materialize a `UnifiedResponse` deterministically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cassette {
    pub schema_version: u32,
    pub key: CassetteKey,
    pub recorded_at: DateTime<Utc>,
    /// The request that was captured. Used for drift-check at replay time:
    /// if the inbound request shape differs materially from the recording,
    /// we should fail loud (real impl uses a SHA-256 hash; spike compares
    /// the typed shape).
    pub request: UnifiedCall,
    pub response: UnifiedResponse,
    pub metadata: CassetteMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteMetadata {
    pub target: TargetKey,
    pub dimensions: BTreeMap<DimensionKey, DimensionValue>,
}

impl Cassette {
    pub const CURRENT_SCHEMA: u32 = 1;
}
