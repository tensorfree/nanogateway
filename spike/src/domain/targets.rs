//! Targets — what's being addressed downstream.
//!
//! Per targets.md: four transport-independent concepts (Model, Provider,
//! WireFormat, ModelDeployment) plus Translation as the cross-cutting mechanism.
//!
//! The `Target` enum is the cross-cutting key for per-call addressing — uniform
//! across LLM-call traffic and tool-call (MCP) traffic, so cross-cutting
//! Middlewares (rate-limit, ACL, audit) read it without branching on traffic
//! shape. The test from `tool-governance.md`: *"if an LLM rate-limit Middleware
//! can't be used directly on MCP tool calls without modification, transport
//! and domain are still conflated."*

use serde::{Deserialize, Serialize};

use super::names::ToolName;

// NOTE (FINDING F27): there is deliberately NO `Region` type. The v3 docs
// deprecated cloud `Region` as a domain primitive in favor of **Data Boundary**
// (+ Jurisdiction / residency) — the compliance concept. A cloud region is an
// infra detail of *where a Deployment runs*, not a first-class domain noun. The
// old `Region` enum here was vestigial (defined, never used) and is removed.

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WireFormatId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeploymentId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UpstreamId(pub String);

/// Where a `Forward` relays to — the resolved upstream destination of a
/// passthrough. The provider it belongs to, the host to dial, and the
/// SDK-native path (the request path with the `/v1/proxy/{provider}` prefix
/// stripped). Renders as `host/path` for assertions and logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Upstream {
    pub provider: ProviderId,
    pub host: super::names::Hostname,
    pub path: super::names::RoutePath,
}

impl std::fmt::Display for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.host, self.path)
    }
}

/// **TrafficKind** — what the call *is*. The third of F2's three axes (Transport /
/// Encoding / TrafficKind), and the governance axis the pipeline keys on (→ `Target`).
///
/// FINDING F9: this consolidates the old `WireFormatKind` and `TrafficShape`,
/// which were the same axis under two names. TrafficKind rides on the Wire Format
/// encoding adapter (each encoding implies a kind — Anthropic Messages ⇒ LLM,
/// MCP JSON-RPC ⇒ Tool) and is surfaced into `Target` once known.
///
/// (Named `TrafficKind`, not `Domain`: "domain" is the DDD *bounded-context*
/// word everywhere else in this codebase — the homonym was a reading hazard.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrafficKind {
    LlmCall,
    ToolCall,
    AgentApi,
    A2aMessage,
}

impl TrafficKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TrafficKind::LlmCall => "llm-call",
            TrafficKind::ToolCall => "tool-call",
            TrafficKind::AgentApi => "agent-api",
            TrafficKind::A2aMessage => "a2a-message",
        }
    }
}

/// Spike-minimal capability matrix. The real type has many more fields
/// (modalities, structured-output, thinking surface, max context, max output,
/// vision, etc.). Sufficient here to demonstrate the Translation fidelity-gap
/// shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityMatrix {
    pub has_tools: bool,
    pub has_vision: bool,
    pub structured_output: StructuredOutput,
    pub max_context: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StructuredOutput {
    #[default]
    None,
    JsonBestEffort,
    JsonSchemaEnforced,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: ModelId,
    pub capabilities: CapabilityMatrix,
}

// NOTE: `Provider` moved to `domain::provider` and became a kind-polymorphic
// trait (LlmProvider | McpServer | …) per FINDINGS F3/F10. The old flat struct
// here was vestigial. `Hostname` is still used by the new kinds.

/// A Wire Format = an **encoding** (F2's second axis) tagged with the **TrafficKind**
/// it implies. The `id` names the encoding (anthropic-messages, openai-chat-…);
/// `domain` is what that encoding's calls *are*.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireFormat {
    pub id: WireFormatId,
    pub traffic_kind: TrafficKind,
}

/// The named `(Model, Provider, WireFormat)` triple — the operational primary.
/// Routing picks Deployments; cost is per-Deployment; rate limits dimension on it.
///
/// FINDING F5: `model` is `Option` — a passthrough Deployment has no known
/// Model (matches targets.md's "Model is a visibility property, may be hidden").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDeployment {
    pub id: DeploymentId,
    pub model: Option<ModelId>,
    pub provider: ProviderId,
    pub wire_format: WireFormatId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Target {
    Llm { deployment: DeploymentId },
    McpTool { upstream: UpstreamId, tool: ToolName },
    // Future: AgentApi { runtime: ... }, A2aMessage { peer: ... }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetKey(pub String);

impl TargetKey {
    pub fn as_str(&self) -> &str { &self.0 }
}

impl std::fmt::Display for TargetKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl Target {
    /// A stable key for rate-limit / audit / metrics dimensions. Same code
    /// reads this for both Llm and McpTool variants — cross-cutting
    /// Middlewares never branch on the Target variant; they read the key.
    pub fn key(&self) -> TargetKey {
        TargetKey(match self {
            Target::Llm { deployment } => format!("llm:{}", deployment.0),
            Target::McpTool { upstream, tool } => format!("mcp:{}:{}", upstream.0, tool),
        })
    }
}

/// Translation verdict — per targets.md `Translation` section. The three
/// outcomes a fidelity Policy can produce. Recorded in the audit envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum TranslationVerdict {
    Proceed,
    ProceedWithDegradation { gaps: Vec<FidelityGap> },
    RejectAndFallBack { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FidelityGap {
    pub feature: String,
    pub source: String,
    pub target: String,
    pub severity: Severity,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    Soft,
    Hard,
}
