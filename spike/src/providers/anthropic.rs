//! Anthropic — a code-owned provider unit (crate stand-in:
//! `nanogateway-provider-anthropic`).
//!
//! **Everything here is a fact about Anthropic, known at compile time:** its
//! transport (HTTP + SSE), its hostname, its wire format (Anthropic Messages),
//! and its model catalog. Config never repeats any of it — it only says
//! `use = "anthropic", at = "<path>"` (F13). Adding/removing a model is an edit
//! *here*, in the vendor's own unit, not in every operator's config.

use crate::domain::names::Hostname;
use crate::domain::provider::{LlmProvider, ModeledRoute, Provider};
use crate::domain::targets::{DeploymentId, ModelDeployment, ModelId, ProviderId, WireFormatId};
use crate::domain::transport::Transport;

use super::ProviderRegistry;

pub const KEY: &str = "anthropic";

/// Self-registration hook — called by the composition root.
pub fn register(r: &mut ProviderRegistry) {
    r.register(KEY, build);
}

/// Construct the Anthropic provider. ALL facts are baked in — including the
/// SDK-native path the Anthropic SDK speaks (`/v1/messages`). The gateway
/// surface becomes `/v1/proxy/anthropic/v1/messages`, so a customer's only
/// change is `base_url = …/v1/proxy/anthropic` (F17).
pub fn build() -> Box<dyn Provider> {
    Box::new(LlmProvider {
        id: ProviderId(KEY.to_string()),
        hostname: Hostname::new("api.anthropic.com"),
        transport: Transport::HTTP_SSE,
        deployments: catalog(),
        // The gateway owns all of `/v1/proxy/anthropic/**` and forwards it; it
        // MODELS `/v1/messages` (reads the model via Anthropic Messages). Other
        // Anthropic paths (`/v1/messages/batches`, `/v1/models`, …) still relay,
        // just unmodeled.
        modeled: vec![ModeledRoute::new("/v1/messages", "anthropic-messages")],
        // Anthropic authenticates with `x-api-key: <key>`.
        credential_schema: crate::domain::provider::CredentialSchema::header("x-api-key"),
    })
}

/// Anthropic's known deployments. (A real crate would reconcile this against
/// the live model list / a pinned manifest.)
fn catalog() -> Vec<ModelDeployment> {
    ["claude-opus-4-7", "claude-sonnet-4-6", "claude-haiku-4-5"]
        .into_iter()
        .map(deployment)
        .collect()
}

fn deployment(model: &str) -> ModelDeployment {
    ModelDeployment {
        id: DeploymentId(format!("{}@{}", model, KEY)),
        model: Some(ModelId(model.to_string())),
        provider: ProviderId(KEY.to_string()),
        wire_format: WireFormatId("anthropic-messages".to_string()),
    }
}

// Link-time self-registration (FINDING F18): no central list names this provider.
inventory::submit! { crate::providers::ProviderRegistrar(register) }
