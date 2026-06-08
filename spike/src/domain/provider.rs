//! Provider — a backend the gateway attaches to. **Kind-polymorphic.**
//!
//! FINDING F3: Provider is not LLM-specific. An LLM API, an MCP server, a
//! toolbox, an A2A peer, a vendor agent runtime — all are *kinds of Provider*.
//! Each advertises a different unit (LLM → Deployments, MCP → Tools, A2A →
//! Skills) but the mechanism is uniform: **advertise what you serve → mount
//! routes**. This is the dual of the `Target` enum: `Target` unified the
//! *addressing* side; `Provider` unifies the *backend* side.
//!
//! FINDING F4: the gateway's route surface is a **projection of its configured
//! Providers**. Configure a Provider → it mounts routes. Remove it → its routes
//! vanish. No Provider, no route. Routes are not an independent config axis.
//!
//! FINDING F10: previously `Provider` was a vestigial struct (never used). Made
//! real here: a Provider is the gateway's *construction unit*, not a lookup record.

use serde::{Deserialize, Serialize};

use super::names::{Hostname, RoutePath, ToolName};
use super::targets::{TrafficKind, ModelDeployment, ProviderId, WireFormatId};
use super::transport::Transport;

/// How a mount claims request paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteMatch {
    /// The request path must EQUAL the mount path — control-plane / admin routes.
    Exact,
    /// The mount owns the whole SUBTREE under its path: any request under
    /// `/v1/proxy/{provider}/…` matches. This is the passthrough default — the
    /// gateway forwards the vendor's entire surface and never validates a path
    /// (an unknown route is the *provider's* 404, not ours).
    Subtree,
}

/// A route a Provider (or plugin) projects onto the gateway surface. Carries
/// route *existence* (path + how it matches + domain) only — per-call behavior
/// is decided at runtime by the plugins, not encoded on the route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteMount {
    pub path: RoutePath,
    pub traffic_kind: TrafficKind,
    pub match_kind: RouteMatch,
}

impl RouteMount {
    /// Does this mount serve `request`? (Exact equality, or subtree containment
    /// anchored on the path-segment boundary.)
    pub fn serves(&self, request: &RoutePath) -> bool {
        match self.match_kind {
            RouteMatch::Exact => self.path == *request,
            RouteMatch::Subtree => {
                let base = self.path.as_str();
                let p = request.as_str();
                p == base || p.strip_prefix(base).is_some_and(|rest| rest.starts_with('/'))
            }
        }
    }
}

/// The universal route-mounting seam. Implemented by **Providers** (data-plane
/// routes) *and* **plugins** (control-plane / admin routes). Route-mounting is
/// the one mechanism by which anything appears on the gateway surface.
pub trait MountsRoutes {
    fn routes(&self) -> Vec<RouteMount>;
}

/// The **key schema** — how a provider expects the gateway's upstream credential on
/// the wire. Provider knowledge (like `hostname`), not config: Anthropic uses
/// `x-api-key: {key}`, OpenAI uses `Authorization: Bearer {key}`. `format` carries a
/// `{key}` placeholder. The credentials plane resolves *which* secret; this says
/// *how* to attach it. (Single-header today; a multi-field schema — e.g. AWS SigV4 —
/// is a later extension.)
#[derive(Debug, Clone)]
pub struct CredentialSchema {
    pub header: String,
    pub format: String,
}

impl CredentialSchema {
    /// A bare-key header (`x-api-key: <key>`).
    pub fn header(name: impl Into<String>) -> Self {
        Self { header: name.into(), format: "{key}".to_string() }
    }
    /// The common `Authorization: Bearer <key>`.
    pub fn bearer() -> Self {
        Self { header: "authorization".to_string(), format: "Bearer {key}".to_string() }
    }
}

/// A backend the gateway can attach to. A Provider OWNS its `/v1/proxy/{id}/**`
/// subtree (it mounts one Subtree route) and declares its Transport. The *kind*
/// (LLM / MCP / …) is opaque to a passthrough — it sees only `transport()` and
/// relays bytes.
pub trait Provider: MountsRoutes + Send + Sync {
    fn id(&self) -> &ProviderId;
    fn transport(&self) -> Transport;
    /// The host to relay to (the default, or a config override — F30).
    fn hostname(&self) -> &Hostname;
    /// The provider's **key schema** — how to inject the gateway's upstream
    /// credential. Default `Authorization: Bearer {key}`; providers override.
    fn credential_schema(&self) -> CredentialSchema {
        CredentialSchema::bearer()
    }
    /// The Wire Format for a **modeled** route (keyed by the SDK-native path, the
    /// request path with the `/v1/proxy/{id}` prefix stripped) — the routes where
    /// the gateway knows how to *read* (model now, usage later). `None` for any
    /// other path under the prefix: it's still forwarded, just not modeled. This
    /// is NOT a routing allowlist — routing is subtree ownership; this only says
    /// "here's where I can extract."
    fn wire_format(&self, _upstream_path: &RoutePath) -> Option<WireFormatId> {
        None
    }
    /// The provider's **canonical modeled path** — the SDK-native path a route-less
    /// resolution (a fallback target named by provider, not by inbound route) dials. `None`
    /// for a provider that models nothing (byte-blind passthrough). Generic: it's how
    /// "dispatch to provider X" becomes a concrete `Upstream` without an inbound path.
    fn canonical_path(&self) -> Option<RoutePath> {
        None
    }
}

/// `/v1/proxy/{id}` — the subtree prefix a provider owns.
fn proxy_prefix(id: &ProviderId) -> RoutePath {
    RoutePath::new(format!("/v1/proxy/{}", id.0))
}

// ── Kind 1: LLM API backend ─────────────────────────────────────────────────

/// An LLM API provider (Anthropic, OpenAI, Bedrock per region). It **owns its
/// whole `/v1/proxy/{id}/**` subtree** (one `Subtree` mount — see [`MountsRoutes`]
/// impl) and advertises `ModelDeployment`s. Separately it lists the routes it
/// **models** (`modeled`) — where it knows the wire format and can read — which
/// is a read-capability map, NOT the route surface (everything under the subtree
/// forwards regardless). See FINDING F44.
#[derive(Debug, Clone)]
pub struct LlmProvider {
    pub id: ProviderId,
    pub hostname: Hostname,
    pub transport: Transport,
    pub deployments: Vec<ModelDeployment>,
    /// The routes this provider **models** — the SDK-native paths where the
    /// gateway knows the Wire Format and can therefore *read* (extract the model
    /// now, usage later). `/v1/messages` → Anthropic Messages; `/v1/chat/completions`
    /// → OpenAI Chat; `/v1/embeddings` → OpenAI Embeddings. This is NOT the route
    /// surface — the provider forwards its WHOLE `/v1/proxy/{id}/**` subtree; these
    /// are just the paths it can introspect. Anything else relays unmodeled.
    pub modeled: Vec<ModeledRoute>,
    /// The provider's **key schema** — how the gateway's upstream credential is
    /// attached (Anthropic `x-api-key`, OpenAI `Authorization: Bearer`). Baked per
    /// vendor (vendor identity is code, F13).
    pub credential_schema: CredentialSchema,
}

/// A route the gateway models: the SDK-native path + the Wire Format it speaks.
/// The format is per-path because one provider speaks several (OpenAI: Chat on
/// `/v1/chat/completions`, Embeddings on `/v1/embeddings`).
#[derive(Debug, Clone)]
pub struct ModeledRoute {
    pub path: RoutePath,
    pub wire_format: WireFormatId,
}

impl ModeledRoute {
    pub fn new(path: impl Into<String>, wire_format: impl Into<String>) -> Self {
        Self { path: RoutePath::new(path.into()), wire_format: WireFormatId(wire_format.into()) }
    }
}

impl MountsRoutes for LlmProvider {
    fn routes(&self) -> Vec<RouteMount> {
        // ONE mount: the provider owns its whole `/v1/proxy/{id}` subtree.
        vec![RouteMount {
            path: proxy_prefix(&self.id),
            traffic_kind: TrafficKind::LlmCall,
            match_kind: RouteMatch::Subtree,
        }]
    }
}

impl Provider for LlmProvider {
    fn id(&self) -> &ProviderId { &self.id }
    fn transport(&self) -> Transport { self.transport }
    fn hostname(&self) -> &Hostname { &self.hostname }
    fn credential_schema(&self) -> CredentialSchema { self.credential_schema.clone() }
    fn wire_format(&self, upstream_path: &RoutePath) -> Option<WireFormatId> {
        self.modeled.iter().find(|m| m.path == *upstream_path).map(|m| m.wire_format.clone())
    }
    fn canonical_path(&self) -> Option<RoutePath> {
        // The first modeled route is the provider's primary surface (Chat for OpenAI,
        // Messages for Anthropic) — what a by-provider fallback target dials.
        self.modeled.first().map(|m| m.path.clone())
    }
}

// ── Kind 2: MCP server backend (the forcing second kind) ────────────────────

/// An MCP server provider (github MCP, filesystem MCP). Advertises tools;
/// mounts an MCP route. A *structurally different* backend than LLM — its
/// presence proves the projection abstraction holds across kinds.
#[derive(Debug, Clone)]
pub struct McpServer {
    pub id: ProviderId,
    pub hostname: Hostname,
    pub transport: Transport,
    pub tools: Vec<ToolName>,
}

impl MountsRoutes for McpServer {
    fn routes(&self) -> Vec<RouteMount> {
        // The MCP server owns its whole `/v1/proxy/{id}` subtree (one virtual
        // server; tools namespaced under it). No modeled LLM Wire Format — MCP is
        // its own protocol, so `wire_format` (the trait default) is `None`.
        vec![RouteMount {
            path: proxy_prefix(&self.id),
            traffic_kind: TrafficKind::ToolCall,
            match_kind: RouteMatch::Subtree,
        }]
    }
}

impl Provider for McpServer {
    fn id(&self) -> &ProviderId { &self.id }
    fn transport(&self) -> Transport { self.transport }
    fn hostname(&self) -> &Hostname { &self.hostname }
}

// ── Construction note (F13/F14) ──────────────────────────────────────────────
//
// There is deliberately NO `ProviderConfig` / `instantiate()` here. A Provider
// is NOT built from config-supplied transport/host/wire-format/deployments —
// those are vendor facts owned by the provider's own crate (`providers/`).
// Config references a known provider by key (`providers::ProviderMount`); the
// `providers::registry()` builds it. See FINDING F13.

#[cfg(test)]
mod tests {
    //! Proves F3 + F4: two structurally different Provider kinds project routes
    //! through one uniform mechanism, and the route surface is exactly the
    //! union of what's configured. No Provider → no route.

    use super::*;
    use crate::domain::targets::{DeploymentId, ModelId, WireFormatId};

    fn llm() -> LlmProvider {
        LlmProvider {
            id: ProviderId("anthropic".into()),
            hostname: Hostname::new("api.anthropic.com"),
            transport: Transport::HTTP_SSE,
            deployments: vec![ModelDeployment {
                id: DeploymentId("claude-opus-4-7@anthropic".into()),
                model: Some(ModelId("claude-opus-4-7".into())),
                provider: ProviderId("anthropic".into()),
                wire_format: WireFormatId("anthropic-messages".into()),
            }],
            modeled: vec![ModeledRoute::new("/v1/messages", "anthropic-messages")],
            credential_schema: CredentialSchema::header("x-api-key"),
        }
    }

    fn mcp() -> McpServer {
        McpServer {
            id: ProviderId("github".into()),
            hostname: Hostname::new("mcp.github.local"),
            transport: Transport::STDIO,
            tools: vec![ToolName::new("list_issues")],
        }
    }

    /// The gateway's route surface = projection of configured Providers,
    /// regardless of kind. This is the function `main`'s boot loop runs.
    fn project(providers: &[&dyn Provider]) -> Vec<RouteMount> {
        providers.iter().flat_map(|p| p.routes()).collect()
    }

    #[test]
    fn no_provider_no_route() {
        assert_eq!(project(&[]).len(), 0, "a gateway with no Providers has no routes");
    }

    #[test]
    fn each_provider_kind_owns_its_subtree() {
        let llm = llm();
        let mcp = mcp();
        let routes = project(&[&llm, &mcp]);
        // Each provider mounts ONE subtree at its `/v1/proxy/{id}` prefix — the
        // gateway owns the whole vendor surface, not an enumerated path list.
        assert_eq!(routes.len(), 2);
        let anthropic = routes.iter().find(|r| r.path.as_str() == "/v1/proxy/anthropic").unwrap();
        assert_eq!(anthropic.match_kind, RouteMatch::Subtree);
        assert_eq!(anthropic.traffic_kind, TrafficKind::LlmCall);
        // It SERVES any path under the prefix — the enumerated route AND its
        // sub-resources — but not a sibling provider's prefix.
        assert!(anthropic.serves(&RoutePath::new("/v1/proxy/anthropic/v1/messages")));
        assert!(anthropic.serves(&RoutePath::new("/v1/proxy/anthropic/v1/messages/batches/abc")));
        assert!(!anthropic.serves(&RoutePath::new("/v1/proxy/anthropic-eu/v1/messages")));
        assert!(!anthropic.serves(&RoutePath::new("/v1/proxy/github/mcp")));

        let github = routes.iter().find(|r| r.path.as_str() == "/v1/proxy/github").unwrap();
        assert_eq!(github.match_kind, RouteMatch::Subtree);
        assert_eq!(github.traffic_kind, TrafficKind::ToolCall);
    }

    #[test]
    fn models_known_routes_relays_the_rest() {
        let llm = llm();
        // A MODELED route resolves its Wire Format (the gateway can read it)…
        assert_eq!(
            llm.wire_format(&RoutePath::new("/v1/messages")),
            Some(WireFormatId("anthropic-messages".into()))
        );
        // …while any other path under the subtree has no modeled format: it still
        // forwards (it `serves`), just unmodeled (no extraction).
        assert_eq!(llm.wire_format(&RoutePath::new("/v1/messages/batches")), None);
        assert_eq!(llm.wire_format(&RoutePath::new("/v1/models")), None);
    }

    #[test]
    fn removing_a_provider_removes_its_routes() {
        let mcp = mcp();
        let only_mcp = project(&[&mcp]);
        assert_eq!(only_mcp.len(), 1);
        assert_eq!(only_mcp[0].traffic_kind, TrafficKind::ToolCall);
        // The LLM route is simply absent — not configured-out, just not projected.
    }

    #[test]
    fn passthrough_sees_only_transport_not_kind() {
        // A passthrough proxy reads `transport()` + `routes()` and relays bytes.
        // It never branches on whether the Provider is LLM or MCP.
        let llm = llm();
        let mcp = mcp();
        for p in [&llm as &dyn Provider, &mcp as &dyn Provider] {
            let t = p.transport();
            // The only fact the passthrough needs: does the response stream?
            let _ = t.server_streams();
            assert!(!p.routes().is_empty());
        }
    }
}
