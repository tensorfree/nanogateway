//! OpenAI — a second code-owned provider unit (crate stand-in:
//! `nanogateway-provider-openai`).
//!
//! Its existence is the F14 proof: a *new vendor is a new unit*, registered the
//! same way, referenced from config by key — the core, the pipeline, and
//! `main.rs` are untouched. Different hostname, different wire format
//! (OpenAI Chat Completions), different catalog; same mechanism.

use crate::domain::names::Hostname;
use crate::domain::provider::{LlmProvider, ModeledRoute, Provider};
use crate::domain::targets::{DeploymentId, ModelDeployment, ModelId, ProviderId, WireFormatId};
use crate::domain::transport::Transport;

use super::ProviderRegistry;

pub const KEY: &str = "openai";

pub fn register(r: &mut ProviderRegistry) {
    r.register(KEY, build);
}

pub fn build() -> Box<dyn Provider> {
    Box::new(LlmProvider {
        id: ProviderId(KEY.to_string()),
        hostname: Hostname::new("api.openai.com"),
        transport: Transport::HTTP_SSE,
        deployments: catalog(),
        // The gateway owns all of `/v1/proxy/openai/**`. It MODELS two routes,
        // each its OWN Wire Format (distinct request shapes): Chat Completions and
        // Embeddings. Any other OpenAI path (`/v1/files/{id}`, `/v1/models`, …)
        // still relays, just unmodeled — proving the gateway is neither Chat- nor
        // LLM-specific.
        modeled: vec![
            ModeledRoute::new("/v1/chat/completions", "openai-chat-completions"),
            ModeledRoute::new("/v1/embeddings", "openai-embeddings"),
        ],
        // OpenAI authenticates with `Authorization: Bearer <key>`.
        credential_schema: crate::domain::provider::CredentialSchema::bearer(),
    })
}

fn catalog() -> Vec<ModelDeployment> {
    ["gpt-5", "gpt-5-mini"].into_iter().map(deployment).collect()
}

fn deployment(model: &str) -> ModelDeployment {
    ModelDeployment {
        id: DeploymentId(format!("{}@{}", model, KEY)),
        model: Some(ModelId(model.to_string())),
        provider: ProviderId(KEY.to_string()),
        wire_format: WireFormatId("openai-chat-completions".to_string()),
    }
}

// Link-time self-registration (FINDING F18): no central list names this provider.
inventory::submit! { crate::providers::ProviderRegistrar(register) }
