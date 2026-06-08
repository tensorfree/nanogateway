//! OTEL — the **observability export**: canonical `UnifiedCall`/`UnifiedResponse` → an
//! OpenInference LLM span → an **OTEL Service** (backend-pluggable).
//!
//! This is the *other half* of the translation machinery (Chapter 8). Wire→Unified is already
//! built (the adapters `resolve`/`usage`/`translate` use); the `unified` plugin publishes that
//! canonical shape onto the context. The OTEL plugin shows the SECOND direction wired to a
//! destination: **Unified → a small OpenInference span → the OTEL Service**. We're not pulling in
//! the OpenTelemetry SDK — the point is the *wiring*: the canonical shape normalizes any wire
//! format, and one mapping speaks it. The span carries the
//! [OpenInference](https://github.com/Arize-ai/openinference) LLM semantic-convention attribute
//! names, so a real OTLP exporter would `set_attribute` each key verbatim. The OTEL Service is a
//! port: its **backend** (console / OTLP / in-memory) decides what happens to the span.
//!
//! Like `usage`, this is a POST-EFFECT observability concern: it reads the answer at EOF
//! and emits a span. It never blocks or mutates the call. The core names nothing about it.

use std::any::Any;

use serde::Serialize;

use crate::core::runtime::context::ContextValue;
use crate::domain::targets::ModelId;
use crate::domain::unified::{UnifiedCall, UnifiedResponse};

/// One OpenInference **LLM span** — the canonical call/answer flattened onto the
/// OpenInference semantic-convention attribute names. A real OTLP exporter sets each as a
/// span attribute; we carry them as typed fields and serialize to the flat attribute map
/// via [`attributes`](Self::attributes). Deliberately small: enough to prove the wiring,
/// not a full SDK.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OpenInferenceSpan {
    /// `openinference.span.kind` — always `"LLM"` for an inference call.
    pub span_kind: &'static str,
    /// `llm.model_name`.
    pub model_name: Option<String>,
    /// `llm.input_messages.{i}.message.{role,content}` — the prompt, role-tagged.
    pub input_messages: Vec<SpanMessage>,
    /// `output.value` — the assistant's answer text (flattened from the canonical response).
    pub output_value: String,
    /// `llm.token_count.prompt` / `.completion` / `.total`. `None` when the answer carries
    /// no usage (a streamed delta-only response).
    pub token_count_prompt: Option<u32>,
    pub token_count_completion: Option<u32>,
    pub token_count_total: Option<u32>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SpanMessage {
    pub role: String,
    pub content: String,
}

impl OpenInferenceSpan {
    /// **The wiring point.** Map the canonical call + answer onto an OpenInference span —
    /// the inverse direction of the wire adapters (which produce Unified). One mapping
    /// serves every provider, because both inputs are already vendor-neutral.
    pub fn from_unified(call: &UnifiedCall, response: &UnifiedResponse, model: Option<&ModelId>) -> Self {
        let input_messages = call
            .messages
            .iter()
            .map(|m| SpanMessage { role: m.role.clone(), content: m.content.clone() })
            .collect();
        // Flatten the canonical answer to its text + token counts. Both shapes carry tokens — a
        // single response its own, a streamed one its reassembled usage — so the span is complete
        // either way (no special-casing the wire shape here).
        let (output_value, prompt, completion) = match response {
            UnifiedResponse::Single(s) => (
                // The canonical `content` is JSON: prefer its `content` text field (the shape
                // the adapters use), then a bare string, else the compact JSON as a fallback.
                s.content
                    .get("content")
                    .and_then(|v| v.as_str())
                    .or_else(|| s.content.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| s.content.to_string()),
                Some(s.tokens_in),
                Some(s.tokens_out),
            ),
            UnifiedResponse::Stream { deltas, tokens_in, tokens_out } => (
                deltas.iter().map(|d| d.content.as_str()).collect::<String>(),
                Some(*tokens_in),
                Some(*tokens_out),
            ),
        };
        let total = match (prompt, completion) {
            (Some(p), Some(c)) => Some(p + c),
            _ => None,
        };
        Self {
            span_kind: "LLM",
            model_name: call
                .model
                .as_ref()
                .map(|m| m.0.clone())
                .or_else(|| model.map(|m| m.0.clone())),
            input_messages,
            output_value,
            token_count_prompt: prompt,
            token_count_completion: completion,
            token_count_total: total,
        }
    }

    /// The span as the FLAT OpenInference attribute map a real OTLP exporter would set —
    /// dotted keys, indexed messages. This is what crosses the wire to a collector.
    pub fn attributes(&self) -> serde_json::Map<String, serde_json::Value> {
        use serde_json::{json, Value};
        let mut attrs = serde_json::Map::new();
        attrs.insert("openinference.span.kind".into(), json!(self.span_kind));
        if let Some(model) = &self.model_name {
            attrs.insert("llm.model_name".into(), json!(model));
        }
        for (i, m) in self.input_messages.iter().enumerate() {
            attrs.insert(format!("llm.input_messages.{i}.message.role"), json!(m.role));
            attrs.insert(format!("llm.input_messages.{i}.message.content"), json!(m.content));
        }
        attrs.insert("output.value".into(), json!(self.output_value));
        for (key, v) in [
            ("llm.token_count.prompt", self.token_count_prompt),
            ("llm.token_count.completion", self.token_count_completion),
            ("llm.token_count.total", self.token_count_total),
        ] {
            if let Some(n) = v {
                attrs.insert(key.into(), Value::from(n));
            }
        }
        attrs
    }
}

/// The span as a context value on the OPEN `Extensions` map — the same path `usage`'s
/// `UsageValue` rides. The `otel` plugin puts it so the post-effect trace shows the span
/// generically (a test asserts `extension: { kind: "otel.span/v1", value: {…attributes…} }`,
/// no plugin-specific harness field); `to_json` is the OpenInference attribute map. The sink
/// emit is the *other* action — this one keeps OTEL observable on the open seam.
impl ContextValue for OpenInferenceSpan {
    fn kind(&self) -> &'static str {
        "otel.span/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::Value::Object(self.attributes())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The **OTEL Service** — what consumes exported OTEL data. The `otel` plugin depends only on
/// this trait; *what happens to the span* (log it, push it to an OTLP collector, hold it in
/// memory) is a property of the chosen **backend**. A PORT in the same shape as
/// [`crate::usage::UsageSink`], framed as a service so the backend is swappable per deployment.
pub trait OtelService: Send + Sync + std::fmt::Debug {
    /// Consume one exported span. The backend decides what to do with it.
    fn consume(&self, span: OpenInferenceSpan);
}

/// Backend: log the span's OpenInference attribute map as JSON — the console/stdout exporter, a
/// stand-in for a real OTLP collector (the same seam). The default when nothing else is injected.
#[derive(Debug, Default)]
pub struct ConsoleOtelService;

impl OtelService for ConsoleOtelService {
    fn consume(&self, span: OpenInferenceSpan) {
        let attrs = serde_json::Value::Object(span.attributes());
        println!("[otel] {}", serde_json::to_string(&attrs).unwrap_or_default());
    }
}

/// Backend: keep exported spans in memory. The Service-convention in-memory backend — the default
/// for scenarios and local scripts, and the one a test/observer reads back. Also supports **state
/// ingestion**: pre-seed spans via [`InMemoryOtelService::seeded`] to model a service that already
/// holds prior data.
#[derive(Debug, Default)]
pub struct InMemoryOtelService {
    spans: std::sync::Mutex<Vec<OpenInferenceSpan>>,
}

impl InMemoryOtelService {
    /// Pre-seed the backend with existing spans (state ingestion).
    pub fn seeded(spans: Vec<OpenInferenceSpan>) -> Self {
        Self { spans: std::sync::Mutex::new(spans) }
    }
    /// Snapshot the spans consumed so far — what an observer/test reads back.
    pub fn spans(&self) -> Vec<OpenInferenceSpan> {
        self.spans.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl OtelService for InMemoryOtelService {
    fn consume(&self, span: OpenInferenceSpan) {
        self.spans.lock().unwrap_or_else(|p| p.into_inner()).push(span);
    }
}

