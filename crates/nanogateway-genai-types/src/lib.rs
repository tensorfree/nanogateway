//! Pure data types matching the OpenTelemetry GenAI semantic conventions.
//!
//! The types in this crate mirror the four `gen-ai-*.json` JSON schemas one to
//! one (see <https://opentelemetry.io/docs/specs/semconv/gen-ai/>). JSON output
//! produced by serializing these types validates against those schemas; a
//! deserializer accepts the same.
//!
//! No OpenTelemetry SDK or `tracing` dependency. The crate is `serde`-only so
//! external consumers (CLI tools, test harnesses, alternate exporters) can use
//! it without pulling tonic, gRPC, or the OTel SDK.
//!
//! Both `Serialize` and `Deserialize` are derived on every public type. The v1
//! emission path only ever produces these values, but `Deserialize` is required
//! for the future scripted-extractor seam (a Rhai-style extension producing a
//! JSON object that gets `serde_json::from_value`'d back into these types).

pub mod attributes;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// =============================================================================
// Roles
// =============================================================================

/// The four roles the spec enumerates.
///
/// The spec's `Role` field is defined as `anyOf [enum, string]`, so callers
/// MAY use a custom string. See [`GenAiRole`] for the full type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenAiKnownRole {
    System,
    User,
    Assistant,
    Tool,
}

/// The role of a message — one of the spec's known values, or a custom string
/// when an instrumentation needs to record something outside the enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GenAiRole {
    Known(GenAiKnownRole),
    Custom(String),
}

impl From<GenAiKnownRole> for GenAiRole {
    fn from(value: GenAiKnownRole) -> Self {
        Self::Known(value)
    }
}

// =============================================================================
// Modalities
// =============================================================================

/// The three modalities the spec enumerates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenAiKnownModality {
    Image,
    Video,
    Audio,
}

/// The general modality of a [`GenAiPart::Blob`], [`GenAiPart::Uri`], or
/// [`GenAiPart::File`]. One of the known values, or a custom string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GenAiModality {
    Known(GenAiKnownModality),
    Custom(String),
}

impl From<GenAiKnownModality> for GenAiModality {
    fn from(value: GenAiKnownModality) -> Self {
        Self::Known(value)
    }
}

// =============================================================================
// Finish reasons
// =============================================================================

/// The five finish reasons the spec enumerates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenAiKnownFinishReason {
    Stop,
    Length,
    ContentFilter,
    ToolCall,
    Error,
}

/// Reason a model stopped generating. One of the known values, or a custom
/// string when the provider returns something outside the enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GenAiFinishReason {
    Known(GenAiKnownFinishReason),
    Custom(String),
}

impl From<GenAiKnownFinishReason> for GenAiFinishReason {
    fn from(value: GenAiKnownFinishReason) -> Self {
        Self::Known(value)
    }
}

// =============================================================================
// Message parts
// =============================================================================

/// A single part of a message, per the GenAI spec.
///
/// JSON shape is `{"type": "<variant>", ...fields}`. Named variants cover the
/// spec's enumerated parts plus the `nanogateway.unknown` sentinel for content
/// the gateway couldn't map. The [`GenAiPart::Generic`] variant captures any
/// other `type` string verbatim — the spec's `GenericPart` schema allows this,
/// and inbound JSON with such a `type` round-trips losslessly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPart", into = "RawPart")]
pub enum GenAiPart {
    /// Plain text content sent to or received from the model.
    Text { content: String },

    /// A tool call requested by the model.
    ToolCall {
        id: Option<String>,
        name: String,
        arguments: Value,
    },

    /// A tool call result sent back to the model.
    ToolCallResponse { id: Option<String>, response: Value },

    /// Provider-side tool invocation (e.g. `code_interpreter`, `web_search`).
    /// `server_tool_call` carries the provider-specific shape unchanged.
    ServerToolCall {
        id: Option<String>,
        name: String,
        server_tool_call: Value,
    },

    /// Provider-side tool result.
    ServerToolCallResponse {
        id: Option<String>,
        server_tool_call_response: Value,
    },

    /// Reasoning / thinking content received from the model.
    Reasoning { content: String },

    /// Inline binary payload (base64-encoded when serialized to JSON).
    Blob {
        modality: GenAiModality,
        mime_type: Option<String>,
        content: String,
    },

    /// Remote file reference by URL.
    Uri {
        modality: GenAiModality,
        mime_type: Option<String>,
        uri: String,
    },

    /// Pre-uploaded file reference by opaque ID.
    File {
        modality: GenAiModality,
        mime_type: Option<String>,
        file_id: String,
    },

    /// Gateway sentinel for content nanogateway couldn't map (provider-specific
    /// blocks, storage errors, etc.). Serializes with `type = "nanogateway.unknown"`.
    NanogatewayUnknown { content: Value },

    /// Catch-all for arbitrary `type` strings the gateway doesn't have a named
    /// variant for. Matches the spec's `GenericPart` schema (any `type` plus
    /// any extra fields), so inbound JSON with an unrecognized `type`
    /// round-trips losslessly.
    Generic {
        /// The `type` field as written in the JSON.
        r#type: String,
        /// Every other field on the part, preserved verbatim.
        extra: Map<String, Value>,
    },
}

/// Wire-level shape used to drive [`GenAiPart`]'s `Serialize`/`Deserialize`
/// via `#[serde(try_from = ..., into = ...)]`. Captures the type tag plus any
/// fields beyond it; named variants are dispatched on the tag value, anything
/// else falls through to [`GenAiPart::Generic`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawPart {
    #[serde(rename = "type")]
    r#type: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl From<GenAiPart> for RawPart {
    fn from(part: GenAiPart) -> Self {
        fn raw(r#type: &'static str, rest: Map<String, Value>) -> RawPart {
            RawPart {
                r#type: r#type.to_owned(),
                rest,
            }
        }
        fn insert_some<V: Into<Value>>(map: &mut Map<String, Value>, key: &str, value: Option<V>) {
            if let Some(v) = value {
                map.insert(key.to_owned(), v.into());
            }
        }
        fn insert<V: Into<Value>>(map: &mut Map<String, Value>, key: &str, value: V) {
            map.insert(key.to_owned(), value.into());
        }
        fn insert_modality(map: &mut Map<String, Value>, modality: GenAiModality) {
            map.insert(
                "modality".to_owned(),
                serde_json::to_value(modality).unwrap_or(Value::Null),
            );
        }
        match part {
            GenAiPart::Text { content } => {
                let mut m = Map::new();
                insert(&mut m, "content", content);
                raw("text", m)
            }
            GenAiPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                let mut m = Map::new();
                insert_some(&mut m, "id", id);
                insert(&mut m, "name", name);
                m.insert("arguments".to_owned(), arguments);
                raw("tool_call", m)
            }
            GenAiPart::ToolCallResponse { id, response } => {
                let mut m = Map::new();
                insert_some(&mut m, "id", id);
                m.insert("response".to_owned(), response);
                raw("tool_call_response", m)
            }
            GenAiPart::ServerToolCall {
                id,
                name,
                server_tool_call,
            } => {
                let mut m = Map::new();
                insert_some(&mut m, "id", id);
                insert(&mut m, "name", name);
                m.insert("server_tool_call".to_owned(), server_tool_call);
                raw("server_tool_call", m)
            }
            GenAiPart::ServerToolCallResponse {
                id,
                server_tool_call_response,
            } => {
                let mut m = Map::new();
                insert_some(&mut m, "id", id);
                m.insert(
                    "server_tool_call_response".to_owned(),
                    server_tool_call_response,
                );
                raw("server_tool_call_response", m)
            }
            GenAiPart::Reasoning { content } => {
                let mut m = Map::new();
                insert(&mut m, "content", content);
                raw("reasoning", m)
            }
            GenAiPart::Blob {
                modality,
                mime_type,
                content,
            } => {
                let mut m = Map::new();
                insert_modality(&mut m, modality);
                insert_some(&mut m, "mime_type", mime_type);
                insert(&mut m, "content", content);
                raw("blob", m)
            }
            GenAiPart::Uri {
                modality,
                mime_type,
                uri,
            } => {
                let mut m = Map::new();
                insert_modality(&mut m, modality);
                insert_some(&mut m, "mime_type", mime_type);
                insert(&mut m, "uri", uri);
                raw("uri", m)
            }
            GenAiPart::File {
                modality,
                mime_type,
                file_id,
            } => {
                let mut m = Map::new();
                insert_modality(&mut m, modality);
                insert_some(&mut m, "mime_type", mime_type);
                insert(&mut m, "file_id", file_id);
                raw("file", m)
            }
            GenAiPart::NanogatewayUnknown { content } => {
                let mut m = Map::new();
                m.insert("content".to_owned(), content);
                raw("nanogateway.unknown", m)
            }
            GenAiPart::Generic { r#type, extra } => RawPart {
                r#type,
                rest: extra,
            },
        }
    }
}

impl TryFrom<RawPart> for GenAiPart {
    type Error = serde_json::Error;

    fn try_from(raw: RawPart) -> Result<Self, Self::Error> {
        let from_rest = |rest: Map<String, Value>| Value::Object(rest);
        match raw.r#type.as_str() {
            "text" => {
                #[derive(Deserialize)]
                struct Body {
                    content: String,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::Text { content: b.content })
            }
            "tool_call" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    id: Option<String>,
                    name: String,
                    #[serde(default)]
                    arguments: Value,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::ToolCall {
                    id: b.id,
                    name: b.name,
                    arguments: b.arguments,
                })
            }
            "tool_call_response" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    id: Option<String>,
                    response: Value,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::ToolCallResponse {
                    id: b.id,
                    response: b.response,
                })
            }
            "server_tool_call" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    id: Option<String>,
                    name: String,
                    server_tool_call: Value,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::ServerToolCall {
                    id: b.id,
                    name: b.name,
                    server_tool_call: b.server_tool_call,
                })
            }
            "server_tool_call_response" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    id: Option<String>,
                    server_tool_call_response: Value,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::ServerToolCallResponse {
                    id: b.id,
                    server_tool_call_response: b.server_tool_call_response,
                })
            }
            "reasoning" => {
                #[derive(Deserialize)]
                struct Body {
                    content: String,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::Reasoning { content: b.content })
            }
            "blob" => {
                #[derive(Deserialize)]
                struct Body {
                    modality: GenAiModality,
                    #[serde(default)]
                    mime_type: Option<String>,
                    content: String,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::Blob {
                    modality: b.modality,
                    mime_type: b.mime_type,
                    content: b.content,
                })
            }
            "uri" => {
                #[derive(Deserialize)]
                struct Body {
                    modality: GenAiModality,
                    #[serde(default)]
                    mime_type: Option<String>,
                    uri: String,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::Uri {
                    modality: b.modality,
                    mime_type: b.mime_type,
                    uri: b.uri,
                })
            }
            "file" => {
                #[derive(Deserialize)]
                struct Body {
                    modality: GenAiModality,
                    #[serde(default)]
                    mime_type: Option<String>,
                    file_id: String,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::File {
                    modality: b.modality,
                    mime_type: b.mime_type,
                    file_id: b.file_id,
                })
            }
            "nanogateway.unknown" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    content: Value,
                }
                let b: Body = serde_json::from_value(from_rest(raw.rest))?;
                Ok(GenAiPart::NanogatewayUnknown { content: b.content })
            }
            _ => Ok(GenAiPart::Generic {
                r#type: raw.r#type,
                extra: raw.rest,
            }),
        }
    }
}

// =============================================================================
// Messages
// =============================================================================

/// A message in the input array — `gen_ai.input.messages`.
///
/// Matches the `ChatMessage` schema in `gen-ai-input-messages.json`. Input
/// messages do NOT carry a `finish_reason`; that's only on output messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenAiInputMessage {
    pub role: GenAiRole,
    pub parts: Vec<GenAiPart>,
    /// Participant name (OpenAI's `name` field). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A message in the output array — `gen_ai.output.messages`.
///
/// Matches the `OutputMessage` schema in `gen-ai-output-messages.json`. Each
/// output message corresponds to exactly one model generation
/// (choice/candidate) and MUST carry a `finish_reason` per spec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenAiOutputMessage {
    pub role: GenAiRole,
    pub parts: Vec<GenAiPart>,
    pub finish_reason: GenAiFinishReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

// =============================================================================
// Tool definitions
// =============================================================================

/// A tool definition — `gen_ai.tool.definitions`.
///
/// Spec defines `FunctionToolDefinition` (type=function) plus a
/// `GenericToolDefinition` fallthrough for arbitrary tool kinds (anything with
/// a `type` and `name`, plus arbitrary extra fields). Both round-trip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTool", into = "RawTool")]
pub enum GenAiToolDefinition {
    /// A function tool. Description and parameters are spec-discouraged from
    /// being populated by default (they can be large); `Option<_>` here makes
    /// that opt-in.
    Function {
        name: String,
        description: Option<String>,
        /// JSON Schema (draft-07) describing the tool parameters.
        parameters: Option<Value>,
    },
    /// Any other tool kind — `type` is preserved verbatim, `extra` captures
    /// every field beyond `type` and `name`. Matches the spec's
    /// `GenericToolDefinition` schema.
    Generic {
        r#type: String,
        name: String,
        extra: Map<String, Value>,
    },
}

/// Wire-level shape used to drive [`GenAiToolDefinition`]'s
/// `Serialize`/`Deserialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawTool {
    #[serde(rename = "type")]
    r#type: String,
    name: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl From<GenAiToolDefinition> for RawTool {
    fn from(tool: GenAiToolDefinition) -> Self {
        match tool {
            GenAiToolDefinition::Function {
                name,
                description,
                parameters,
            } => {
                let mut rest = Map::new();
                if let Some(d) = description {
                    rest.insert("description".to_owned(), Value::String(d));
                }
                if let Some(p) = parameters {
                    rest.insert("parameters".to_owned(), p);
                }
                RawTool {
                    r#type: "function".to_owned(),
                    name,
                    rest,
                }
            }
            GenAiToolDefinition::Generic {
                r#type,
                name,
                extra,
            } => RawTool {
                r#type,
                name,
                rest: extra,
            },
        }
    }
}

impl TryFrom<RawTool> for GenAiToolDefinition {
    type Error = serde_json::Error;

    fn try_from(raw: RawTool) -> Result<Self, Self::Error> {
        match raw.r#type.as_str() {
            "function" => {
                #[derive(Deserialize)]
                struct Body {
                    #[serde(default)]
                    description: Option<String>,
                    #[serde(default)]
                    parameters: Option<Value>,
                }
                let b: Body = serde_json::from_value(Value::Object(raw.rest))?;
                Ok(GenAiToolDefinition::Function {
                    name: raw.name,
                    description: b.description,
                    parameters: b.parameters,
                })
            }
            _ => Ok(GenAiToolDefinition::Generic {
                r#type: raw.r#type,
                name: raw.name,
                extra: raw.rest,
            }),
        }
    }
}

// =============================================================================
// Top-level array aliases
// =============================================================================

/// `gen_ai.input.messages` — a list of input messages sent to the model.
pub type GenAiInputMessages = Vec<GenAiInputMessage>;

/// `gen_ai.output.messages` — a list of output messages from the model.
pub type GenAiOutputMessages = Vec<GenAiOutputMessage>;

/// `gen_ai.system_instructions` — a list of message parts representing system
/// instructions. The schema permits the same part shapes that messages do
/// (minus the message-level wrapping), so we reuse [`GenAiPart`] directly.
pub type GenAiSystemInstructions = Vec<GenAiPart>;

/// `gen_ai.tool.definitions` — a list of tools available to the model.
pub type GenAiToolDefinitions = Vec<GenAiToolDefinition>;

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn role_known_serializes_as_lowercase() {
        let role = GenAiRole::Known(GenAiKnownRole::Assistant);
        let json = serde_json::to_value(&role).unwrap();
        assert_eq!(json, json!("assistant"));
    }

    #[test]
    fn role_custom_serializes_as_string() {
        let role = GenAiRole::Custom("developer".into());
        let json = serde_json::to_value(&role).unwrap();
        assert_eq!(json, json!("developer"));
    }

    #[test]
    fn role_known_deserializes_from_string() {
        let role: GenAiRole = serde_json::from_value(json!("user")).unwrap();
        assert_eq!(role, GenAiRole::Known(GenAiKnownRole::User));
    }

    #[test]
    fn role_unknown_deserializes_as_custom() {
        let role: GenAiRole = serde_json::from_value(json!("developer")).unwrap();
        assert_eq!(role, GenAiRole::Custom("developer".into()));
    }

    #[test]
    fn finish_reason_content_filter_serializes_with_underscore() {
        let r = GenAiFinishReason::Known(GenAiKnownFinishReason::ContentFilter);
        assert_eq!(serde_json::to_value(&r).unwrap(), json!("content_filter"));
    }

    #[test]
    fn part_text_round_trips() {
        let p = GenAiPart::Text {
            content: "hello".into(),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v, json!({"type": "text", "content": "hello"}));
        let back: GenAiPart = serde_json::from_value(v).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn part_tool_call_omits_null_id() {
        let p = GenAiPart::ToolCall {
            id: None,
            name: "get_weather".into(),
            arguments: json!({"city": "Paris"}),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v,
            json!({
                "type": "tool_call",
                "name": "get_weather",
                "arguments": {"city": "Paris"}
            })
        );
    }

    #[test]
    fn part_tool_call_round_trips_with_id() {
        let p = GenAiPart::ToolCall {
            id: Some("call_1".into()),
            name: "get_weather".into(),
            arguments: json!({"city": "Paris"}),
        };
        let v = serde_json::to_value(&p).unwrap();
        let back: GenAiPart = serde_json::from_value(v).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn part_blob_known_modality() {
        let p = GenAiPart::Blob {
            modality: GenAiKnownModality::Image.into(),
            mime_type: Some("image/png".into()),
            content: "AAAA".into(),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v,
            json!({
                "type": "blob",
                "modality": "image",
                "mime_type": "image/png",
                "content": "AAAA"
            })
        );
    }

    #[test]
    fn part_nanogateway_unknown_uses_dotted_type() {
        let p = GenAiPart::NanogatewayUnknown {
            content: json!({"foo": "bar"}),
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v,
            json!({
                "type": "nanogateway.unknown",
                "content": {"foo": "bar"}
            })
        );
    }

    #[test]
    fn output_message_includes_finish_reason() {
        let msg = GenAiOutputMessage {
            role: GenAiKnownRole::Assistant.into(),
            parts: vec![GenAiPart::Text {
                content: "hi".into(),
            }],
            finish_reason: GenAiKnownFinishReason::Stop.into(),
            name: None,
        };
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            v,
            json!({
                "role": "assistant",
                "parts": [{"type": "text", "content": "hi"}],
                "finish_reason": "stop"
            })
        );
    }

    #[test]
    fn input_message_omits_finish_reason() {
        let msg = GenAiInputMessage {
            role: GenAiKnownRole::User.into(),
            parts: vec![GenAiPart::Text {
                content: "hi".into(),
            }],
            name: None,
        };
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            v,
            json!({
                "role": "user",
                "parts": [{"type": "text", "content": "hi"}]
            })
        );
    }

    #[test]
    fn function_tool_definition_minimal() {
        let t = GenAiToolDefinition::Function {
            name: "get_weather".into(),
            description: None,
            parameters: None,
        };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v, json!({"type": "function", "name": "get_weather"}));
    }

    #[test]
    fn part_unknown_type_deserializes_as_generic() {
        let v = json!({"type": "provider_block", "foo": 1, "bar": "baz"});
        let p: GenAiPart = serde_json::from_value(v.clone()).unwrap();
        let GenAiPart::Generic { r#type, extra } = &p else {
            panic!("expected Generic, got {p:?}");
        };
        assert_eq!(r#type, "provider_block");
        assert_eq!(extra.get("foo"), Some(&json!(1)));
        assert_eq!(extra.get("bar"), Some(&json!("baz")));
        // Round-trip preserves the original shape.
        assert_eq!(serde_json::to_value(&p).unwrap(), v);
    }

    #[test]
    fn part_nanogateway_unknown_round_trips_via_named_variant() {
        // `nanogateway.unknown` deserializes to the typed sentinel, not Generic.
        let v = json!({"type": "nanogateway.unknown", "content": {"foo": "bar"}});
        let p: GenAiPart = serde_json::from_value(v.clone()).unwrap();
        assert!(matches!(p, GenAiPart::NanogatewayUnknown { .. }));
        assert_eq!(serde_json::to_value(&p).unwrap(), v);
    }

    #[test]
    fn tool_definition_unknown_type_deserializes_as_generic() {
        let v = json!({"type": "retriever", "name": "search", "config": {"k": 5}});
        let t: GenAiToolDefinition = serde_json::from_value(v.clone()).unwrap();
        let GenAiToolDefinition::Generic {
            r#type,
            name,
            extra,
        } = &t
        else {
            panic!("expected Generic, got {t:?}");
        };
        assert_eq!(r#type, "retriever");
        assert_eq!(name, "search");
        assert_eq!(extra.get("config"), Some(&json!({"k": 5})));
        assert_eq!(serde_json::to_value(&t).unwrap(), v);
    }
}
