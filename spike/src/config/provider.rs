//! ConfigProvider — the dependency-injection seam for config.
//!
//! Per properties.md → Hot reload + abstracted config provider: the gateway
//! consumes config through a *pluggable* `ConfigProvider`. The provider emits
//! `ConfigSnapshot` events on a stream; `main.rs` loops over them and rebuilds
//! the Composer per event. **`main.rs` does not know or care where config
//! comes from.**
//!
//! Any source that can produce snapshots plugs in behind this one trait:
//!
//! | Provider | Stream shape | Emits on |
//! |---|---|---|
//! | `FileConfigProvider` | length-1, then close | boot |
//! | `WatchedFileConfigProvider` | N events | file mtime change |
//! | *(future)* `GithubConfigProvider` | N events | repo poll / webhook |
//! | *(future)* `DbConfigProvider` | N events | DB change-feed / LISTEN-NOTIFY |
//! | *(future)* `ControlPlaneProvider` | N events | REST/gRPC push from the control plane |
//!
//! The static-config case (file) is just *the degenerate stream of length 1*.
//! There is no special "static vs dynamic" code path in `main.rs` — fewer
//! events, same loop. Adding a new config source = a new `impl ConfigProvider`;
//! zero changes to the gateway loop.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use crate::domain::names::LayerName;
use crate::core::runtime::stage::Priority;
use crate::providers::{ProviderKey, ProviderMount};

/// The pluggable config source. `Send` so it can be boxed and injected into
/// the async gateway loop.
pub trait ConfigProvider: Send {
    /// Returns a receiver yielding `ConfigSnapshot`s over the gateway's
    /// lifetime. Closing the channel ends the gateway's config loop (the
    /// file provider closes after one event; a control-plane provider stays
    /// open indefinitely).
    fn subscribe(&self) -> tokio::sync::mpsc::Receiver<ConfigSnapshot>;
}

/// A snapshot of the gateway's config as a value. New snapshots produce new
/// `Composition`s downstream; old snapshots are released when no in-flight
/// calls reference them (MVCC, per properties.md → Hot reload).
///
/// **Config structure:** the top level declares the *set* of enabled plugins
/// (`enable`) and the *set* of mounted providers (`providers`). Ordering is NOT
/// here — Stage priority + the Capability DAG own it (see `pipeline::stage`).
/// The `plugins` map carries *per-plugin* config — each Layer reads its own
/// slice via `LayerName` lookup, mirroring `vcr-plugin.md`'s `[plugins.vcr]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    /// The **set** of enabled plugins (matching `layers::instantiate`). FINDING
    /// F6/F-stage: this is a SET, not an ordered chain — list order is
    /// meaningless. Each plugin declares its Stage; Stage priority orders it,
    /// the Capability DAG breaks ties. Config never sequences middlewares.
    #[serde(default)]
    pub enable: Vec<LayerName>,
    /// **Mounted providers** — a map of `[providers.<name>]` tables (empty body
    /// = all defaults; add `base_url` to re-host). The route surface is a
    /// PROJECTION of these (FINDING F4): each provider contributes
    /// `/v1/proxy/{name}/{its-sdk-paths}`; no provider, no route. The vendor's
    /// transport/host/wire-format/catalog/SDK-paths are CODE, not config
    /// (FINDING F13/F17) — config names only WHICH provider, never where or how.
    #[serde(default)]
    pub providers: BTreeMap<ProviderKey, ProviderMount>,
    /// **Priority overrides** — `{ "rate-limit" = 450 }`. A plugin declares its
    /// DEFAULT position via `Middleware::stage()` (rate-limit → PreDispatchPolicy
    /// = 400); the operator may override the effective priority here to reorder
    /// it among its peers. This is *subordinate to the Capability DAG*: an
    /// override can never place a consumer before its provider — the DAG is the
    /// hard constraint, priority only decides among independent, ready plugins.
    #[serde(default)]
    pub priority: HashMap<LayerName, Priority>,
    /// **Per-call composition refinement rules** (FINDING F23) — OPERATOR
    /// POLICY, not plugin code. "A super-admin bypasses rate-limit" is a config
    /// rule here, never a hardcoded check inside the rate-limit plugin. After
    /// auth/scope resolve, a rule whose condition matches drops the named
    /// middlewares from this call's chain.
    #[serde(default)]
    pub refine: Vec<RefineRule>,
    /// Per-plugin config sections. Each Layer that needs config reads its own
    /// slice by `LayerName`. The value is opaque; each Layer deserializes it
    /// into its typed config struct (`RateLimitConfig`, etc.).
    ///
    /// Why opaque-then-typed: lets new plugins ship with no edit to this file
    /// (additivity property). The `[plugins.*]` block accepts arbitrary
    /// subkeys; each Layer owns its parser.
    #[serde(default)]
    pub plugins: HashMap<LayerName, serde_yaml::Value>,
}

/// A per-call composition refinement rule (FINDING F23) — **operator policy in
/// config, not plugin code**. After auth resolves the Identity's roles, a rule
/// whose `when_role` is present drops the named middlewares from this call's
/// chain. The dropped plugins never learn this happened; the rate-limit plugin
/// has no idea roles or bypass exist. Drops by explicit middleware NAME (never
/// a whole stage — bypassing `authorize` by accident is a footgun).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefineRule {
    /// The role (on the authorizing Identity) that triggers this rule.
    pub when_role: String,
    /// Middleware names to drop from the chain when the role is present.
    #[serde(default)]
    pub drop: Vec<LayerName>,
}

/// A **delta** layered on top of a baseline snapshot — what a scenario (or a
/// per-Tenant override) ADDS. The point of F-delta: never re-list the baseline.
/// A scenario that wants VCR says `enable = ["vcr-record"]`, not the whole
/// chain. Ordering is absent here too — Stage priority owns it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayDelta {
    /// Extra plugins to turn on (union with the baseline set).
    #[serde(default)]
    pub enable: Vec<LayerName>,
    /// Extra providers to mount (unioned onto the baseline; a same-named entry
    /// overrides the baseline mount).
    #[serde(default)]
    pub providers: BTreeMap<ProviderKey, ProviderMount>,
    /// Priority overrides this delta applies (overlaid on the baseline).
    #[serde(default)]
    pub priority: HashMap<LayerName, Priority>,
    /// Refinement rules this delta adds (appended to the baseline).
    #[serde(default)]
    pub refine: Vec<RefineRule>,
    /// Per-plugin config the delta's plugins need (overlaid on the baseline).
    #[serde(default)]
    pub plugins: HashMap<LayerName, serde_yaml::Value>,
}

impl ConfigSnapshot {
    /// Merge a [`GatewayDelta`] onto this baseline → a full snapshot. `enable`
    /// is a SET union (dedup); providers append (deduped); plugins overlay. No
    /// ordering is computed — that's the pipeline's job from Stage priority.
    pub fn with_delta(&self, d: &GatewayDelta) -> ConfigSnapshot {
        let mut enable = self.enable.clone();
        for l in &d.enable {
            if !enable.contains(l) {
                enable.push(l.clone());
            }
        }
        let mut providers = self.providers.clone();
        // Union by name; a same-named delta entry overrides the baseline mount.
        providers.extend(d.providers.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut priority = self.priority.clone();
        priority.extend(d.priority.iter().map(|(k, v)| (k.clone(), *v)));
        let mut refine = self.refine.clone();
        refine.extend(d.refine.iter().cloned());
        let mut plugins = self.plugins.clone();
        plugins.extend(d.plugins.iter().map(|(k, v)| (k.clone(), v.clone())));
        ConfigSnapshot { enable, providers, priority, refine, plugins }
    }
}
