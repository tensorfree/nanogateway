//! ConfigManager — the dependency-injection seam for config.
//!
//! Per properties.md → Hot reload + abstracted config provider: the gateway
//! consumes config through a *pluggable* `ConfigManager`. The provider emits
//! `ConfigSnapshot` events on a stream; `main.rs` loops over them and rebuilds
//! the Composer per event. **`main.rs` does not know or care where config
//! comes from.**
//!
//! Any source that can produce snapshots plugs in behind this one trait:
//!
//! | Provider | Stream shape | Emits on |
//! |---|---|---|
//! | `FileConfigManager` | length-1, then close | boot |
//! | `WatchedFileConfigManager` | N events | file mtime change |
//! | *(future)* `GithubConfigManager` | N events | repo poll / webhook |
//! | *(future)* `DbConfigManager` | N events | DB change-feed / LISTEN-NOTIFY |
//! | *(future)* `ControlPlaneProvider` | N events | REST/gRPC push from the control plane |
//!
//! The static-config case (file) is just *the degenerate stream of length 1*.
//! There is no special "static vs dynamic" code path in `main.rs` — fewer
//! events, same loop. Adding a new config source = a new `impl ConfigManager`;
//! zero changes to the gateway loop.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::domain::names::PluginName;
use crate::core::runtime::stage::Stage;
use crate::providers::ProviderMounts;

/// The pluggable config source. `Send` so it can be boxed and injected into
/// the async gateway loop.
pub trait ConfigManager: Send {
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
/// **Config structure:** there is **no `enable` list**. A plugin is on because
/// it's *configured* — its `[plugins.<name>]` block exists (global) or its
/// `[providers.<p>.plugins.<name>]` block exists (scoped). The active set is
/// DERIVED from presence ([`ConfigSnapshot::active_plugins`]); `resolve` + `relay`
/// are the automatic floor the gateway adds on top. Ordering is NOT config's
/// job — Stage priority + the Capability DAG own it (see `pipeline::stage`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    /// **Mounted providers** — a map of `[providers.<name>]` tables (empty body
    /// = all defaults; add `base_url` to re-host). The route surface is a
    /// PROJECTION of these (FINDING F4): each provider contributes
    /// `/v1/proxy/{name}/{its-sdk-paths}`; no provider, no route. The vendor's
    /// transport/host/wire-format/catalog/SDK-paths are CODE, not config
    /// (FINDING F13/F17) — config names only WHICH provider, never where or how.
    #[serde(default)]
    pub providers: ProviderMounts,
    /// **Priority overrides** — `{ "rate-limit" = 450 }`. A plugin declares its
    /// DEFAULT position via `Middleware::stage()` (rate-limit → PreEffectPolicy
    /// = 400); the operator may override the effective priority here to reorder
    /// it among its peers. This is *subordinate to the Capability DAG*: an
    /// override can never place a consumer before its provider — the DAG is the
    /// hard constraint, priority only decides among independent, ready plugins.
    #[serde(default)]
    pub priority: HashMap<PluginName, Stage>,
    /// **Per-call composition refinement rules** (FINDING F23) — OPERATOR
    /// POLICY, not plugin code. "A super-admin bypasses rate-limit" is a config
    /// rule here, never a hardcoded check inside the rate-limit plugin. After
    /// auth/scope resolve, a rule whose condition matches drops the named
    /// middlewares from this call's chain.
    #[serde(default)]
    pub refine: Vec<RefineRule>,
    /// Per-plugin config sections. Each plugin that needs config reads its own
    /// slice by `PluginName`. The value is opaque; each plugin deserializes it
    /// into its typed config struct (`RateLimitConfig`, etc.).
    ///
    /// Why opaque-then-typed: lets new plugins ship with no edit to this file
    /// (additivity property). The `[plugins.*]` block accepts arbitrary
    /// subkeys; each plugin owns its parser.
    #[serde(default)]
    pub plugins: HashMap<PluginName, serde_yaml::Value>,
    /// **The user directory** — `[users.<id>]` entries the Auth service's in-memory
    /// store is seeded from. A first-class, shared concept (not a plugin): a scenario
    /// DEFINES its user population here, and any authenticator (`apikey`, `idp`)
    /// resolves against it. (In production the directory lives in the Postgres store;
    /// this block is the in-memory backend's source of truth.)
    ///
    /// A **BTreeMap** (not HashMap): plugins fingerprint over `cfg.users`, and
    /// serde serializes a map in iteration order — only a sorted map gives a
    /// *deterministic* fingerprint, so an unchanged directory doesn't look
    /// "changed" on reload (matching `ProviderMounts`).
    #[serde(default)]
    pub users: std::collections::BTreeMap<String, crate::auth::UserSpec>,
    /// **The Auth subsystem's own config** — `[auth.cache]` selects the resolved-
    /// context cache backend (`memory` now; `redis`/multi-layer later), like every
    /// other backend. Built by the composition root, owned by the `AuthService`.
    #[serde(default)]
    pub auth: crate::auth::AuthConfig,
    /// **The authorization policy** — `[[authz.rules]]`. A flat rule list the
    /// composition root compiles into the shared `AuthzEngine`, which guards **both**
    /// planes (proxy `Llm` targets and management `Management` targets). First-class
    /// gateway policy, not a plugin's private config.
    #[serde(default)]
    pub authz: crate::auth::AuthzConfig,
    /// **Upstream credentials** — `[[credentials]]` rules mapping a scope (provider +
    /// optional CEL) to a secret env var. A flat list (TOML array-of-tables); the
    /// composition root builds the shared `Credentials` service from these —
    /// separate from auth (Chapter 2).
    #[serde(default)]
    pub credentials: Vec<crate::credentials::CredentialRuleConfig>,
    /// **Catch-all proxy** — `catch_all = "host.example.com"`. By default an unmatched route
    /// (no provider owns the prefix) is a **404**: the gateway only fronts providers it knows. Set
    /// this and an unmatched route is instead **forwarded verbatim** to `host` — the gateway acts
    /// as a plain reverse proxy for everything else. Known-provider routes are unaffected — they
    /// keep their full governed chain.
    ///
    /// Because that passthrough runs **NO plugin chain** (no auth, no audit, no limits) it is a raw,
    /// **ungoverned** forward — a security footgun if enabled by accident. So it requires a SECOND,
    /// explicit acknowledgement: [`allow_ungoverned_catch_all`](Self::allow_ungoverned_catch_all)
    /// must be `true`, or the build fails (R13). A loud startup line marks it when enabled.
    #[serde(default)]
    pub catch_all: Option<crate::domain::names::Hostname>,
    /// Required acknowledgement for [`catch_all`](Self::catch_all): the operator affirms that an
    /// unmatched route is forwarded **ungoverned** (no auth/audit/limits). `catch_all` set without
    /// this is a build error, never a silent ungoverned passthrough.
    #[serde(default)]
    pub allow_ungoverned_catch_all: bool,
}

/// A per-call composition refinement rule (FINDING F23) — **operator policy in
/// config, not plugin code**. After auth resolves the Identity's roles, a rule
/// whose `when_role` is present drops the named middlewares from this call's
/// chain. The dropped plugins never learn this happened; the rate-limit plugin
/// has no idea roles or bypass exist. Drops by explicit middleware NAME, validated
/// at build (R7): an unknown name is refused (no silent no-op), and a security
/// keystone (`authorize`/`credentials`, `droppable() == false`) can NEVER be
/// dropped — the build fails rather than ever produce an un-authorized call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefineRule {
    /// The role (on the authorizing Identity) that triggers this rule.
    pub when_role: String,
    /// Middleware names to drop from the chain when the role is present.
    #[serde(default)]
    pub drop: Vec<PluginName>,
}

impl ConfigSnapshot {
    /// The set of plugins to instantiate, **derived from presence** — there is
    /// no `enable` list. A plugin is on because its `[plugins.<name>]` block
    /// exists (global) or its `[providers.<p>.plugins.<name>]` block exists
    /// (scoped). Deduped; order is irrelevant — Stage priority + the Capability
    /// DAG sequence the chain. The `resolve` + `relay` floor is NOT here: the
    /// gateway adds it via [`with_floor`](Self::with_floor) on the product path,
    /// so governance fixtures that drive the `Composer` directly stay floor-free.
    pub fn active_plugins(&self) -> Vec<PluginName> {
        let mut layers: Vec<PluginName> = Vec::new();
        let configured = self
            .plugins
            .keys()
            .chain(self.providers.iter().flat_map(|(_, m)| m.plugins.keys()));
        for name in configured {
            if !layers.contains(name) {
                layers.push(name.clone());
            }
        }
        // The data-plane `authorize` middleware is enabled by the presence of any
        // **data-plane** authz rule — an **Llm** rule (`provider`) OR an **MCP tool**
        // rule (`server`). The SAME proxy-side enforcer governs both traffic shapes
        // (it builds the matching `AuthzTarget` per call); only the rule's scope
        // differs. Authorization rules live in top-level `[authz]`, not under
        // `[plugins]`, so this is how the enforcer turns on. (Management-only rule
        // sets need no proxy middleware; the route guards apply the same engine.)
        if self.authz.rules.iter().any(|r| r.provider.is_some() || r.server.is_some()) {
            let authorize = PluginName::new("authorize");
            if !layers.contains(&authorize) {
                layers.push(authorize);
            }
        }
        // Likewise, `[[credentials]]` rules (top-level) enable the `credentials`
        // plugin — the upstream-key injector.
        if !self.credentials.is_empty() {
            let credentials = PluginName::new("credentials");
            if !layers.contains(&credentials) {
                layers.push(credentials);
            }
        }
        // DETERMINISTIC order. `self.plugins` is a `HashMap`, so iterating its keys is
        // nondeterministic across runs. Middlewares are re-ordered by the Composer (Stage +
        // capability DAG + priority), so they're unaffected — but the OTHER planes
        // (routing / admission / selectors / response-transformers) are collected in this order and
        // selected first-wins / applied in-order, so they'd otherwise be order-sensitive run to run.
        // Sort by name for a stable, reproducible composition. (A richer priority / conflict-error
        // contract per plane is the production step; deterministic ordering is the floor.)
        layers.sort();
        layers
    }

    /// Return a clone with the named plugins forced ON by *presence* (an empty
    /// config block) when not already configured. The gateway applies the
    /// automatic `resolve` + `relay` floor this way — without ever writing an
    /// `enable` list, and without the `Composer` knowing those names.
    pub fn with_floor(&self, names: &[&str]) -> ConfigSnapshot {
        let mut next = self.clone();
        for name in names {
            next.plugins
                .entry(PluginName::new(*name))
                .or_insert(serde_yaml::Value::Null);
        }
        next
    }

}
