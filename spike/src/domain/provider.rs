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
use super::targets::{TrafficKind, ModelDeployment, ProviderId};
use super::transport::Transport;

/// A route a Provider (or Layer) projects onto the gateway surface. Carries
/// route *existence* (path + domain) only — per-call behavior is decided at
/// runtime by the plugins, not encoded on the route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteMount {
    pub path: RoutePath,
    pub traffic_kind: TrafficKind,
}

/// The universal route-mounting seam. Implemented by **Providers** (data-plane
/// routes) *and* **Layers** (control-plane / admin routes). Route-mounting is
/// the one mechanism by which anything appears on the gateway surface.
pub trait MountsRoutes {
    fn routes(&self) -> Vec<RouteMount>;
}

/// A backend the gateway can attach to. Every Provider mounts routes (how it
/// appears on the gateway) and declares its Transport (how bytes reach it).
/// The *kind* (LLM / MCP / …) is opaque to a passthrough — it sees only
/// `transport()` and relays bytes.
pub trait Provider: MountsRoutes + Send + Sync {
    fn id(&self) -> &ProviderId;
    fn transport(&self) -> Transport;
    /// The host to relay to (the default, or a config override — F30).
    fn hostname(&self) -> &Hostname;
}

// ── Kind 1: LLM API backend ─────────────────────────────────────────────────

/// An LLM API provider (Anthropic, OpenAI, Bedrock per region). Advertises
/// `ModelDeployment`s and the **SDK-native paths** it permits (`sdk_paths`,
/// e.g. `/v1/messages`). The full route surface is `/v1/proxy/{id}/{sdk_path}`
/// — see [`MountsRoutes`] impl and FINDING F17.
#[derive(Debug, Clone)]
pub struct LlmProvider {
    pub id: ProviderId,
    pub hostname: Hostname,
    pub transport: Transport,
    pub deployments: Vec<ModelDeployment>,
    /// The SDK-native paths this provider accepts (`/v1/messages`, …). These
    /// are *facts about the vendor's API*, owned by the provider crate (F13) —
    /// NOT operator-chosen. A request `POST /v1/proxy/anthropic/v1/messages`
    /// matches `sdk_path = /v1/messages` here.
    pub sdk_paths: Vec<RoutePath>,
}

impl MountsRoutes for LlmProvider {
    fn routes(&self) -> Vec<RouteMount> {
        self.sdk_paths
            .iter()
            .map(|p| RouteMount { path: proxy_route(&self.id, p), traffic_kind: TrafficKind::LlmCall })
            .collect()
    }
}

impl Provider for LlmProvider {
    fn id(&self) -> &ProviderId { &self.id }
    fn transport(&self) -> Transport { self.transport }
    fn hostname(&self) -> &Hostname { &self.hostname }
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
    /// The MCP endpoint path(s) this server exposes (e.g. `/mcp`). Mounted at
    /// `/v1/proxy/{id}/{sdk_path}`, same projection as LLM providers (F17).
    pub sdk_paths: Vec<RoutePath>,
}

impl MountsRoutes for McpServer {
    fn routes(&self) -> Vec<RouteMount> {
        // MCP endpoints. Tools are namespaced under each (one virtual server).
        self.sdk_paths
            .iter()
            .map(|p| RouteMount { path: proxy_route(&self.id, p), traffic_kind: TrafficKind::ToolCall })
            .collect()
    }
}

/// Build the full gateway route from a provider id + an SDK-native path:
/// `/v1/proxy/{id}{sdk_path}` (FINDING F17 — the provider is the URL prefix,
/// the SDK path is preserved after it, mirroring the real
/// `parse_provider_from_path`). `sdk_path` is expected to start with `/`.
fn proxy_route(id: &ProviderId, sdk_path: &RoutePath) -> RoutePath {
    RoutePath::new(format!("/v1/proxy/{}{}", id.0, sdk_path.0))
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
            sdk_paths: vec![RoutePath::new("/v1/messages")],
        }
    }

    fn mcp() -> McpServer {
        McpServer {
            id: ProviderId("github".into()),
            hostname: Hostname::new("mcp.github.local"),
            transport: Transport::STDIO,
            tools: vec![ToolName::new("list_issues")],
            sdk_paths: vec![RoutePath::new("/mcp")],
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
    fn each_provider_kind_mounts_its_route() {
        let llm = llm();
        let mcp = mcp();
        let routes = project(&[&llm, &mcp]);
        assert_eq!(routes.len(), 2);
        // LLM provider → an LLM-domain route at /v1/proxy/{id}/{sdk-path} (F17).
        assert!(routes
            .iter()
            .any(|r| r.path.as_str() == "/v1/proxy/anthropic/v1/messages" && r.traffic_kind == TrafficKind::LlmCall));
        // MCP provider → a Tool-domain route — same projection mechanism, different kind.
        assert!(routes
            .iter()
            .any(|r| r.path.as_str() == "/v1/proxy/github/mcp" && r.traffic_kind == TrafficKind::ToolCall));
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
