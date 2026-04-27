//! Conformance tests: serialize known values, validate against the four
//! vendored OTel GenAI semconv JSON schemas.
//!
//! Schemas vendored from `~/src/semantic-conventions/docs/gen-ai/`:
//! - `gen-ai-input-messages.json`
//! - `gen-ai-output-messages.json`
//! - `gen-ai-system-instructions.json`
//! - `gen-ai-tool-definitions.json`
//!
//! These tests are belt-and-suspenders: the type definitions in `lib.rs`
//! already mirror the schemas, but a passing conformance run verifies that
//! claim against the canonical authority.

use jsonschema::Validator;
use nanogateway_genai_types::{
    GenAiFinishReason, GenAiInputMessage, GenAiInputMessages, GenAiKnownFinishReason,
    GenAiKnownModality, GenAiKnownRole, GenAiOutputMessage, GenAiOutputMessages, GenAiPart,
    GenAiSystemInstructions, GenAiToolDefinition, GenAiToolDefinitions,
};
use serde_json::{Value, json};

const INPUT_MESSAGES_SCHEMA: &str = include_str!("fixtures/gen-ai-input-messages.json");
const OUTPUT_MESSAGES_SCHEMA: &str = include_str!("fixtures/gen-ai-output-messages.json");
const SYSTEM_INSTRUCTIONS_SCHEMA: &str = include_str!("fixtures/gen-ai-system-instructions.json");
const TOOL_DEFINITIONS_SCHEMA: &str = include_str!("fixtures/gen-ai-tool-definitions.json");

#[expect(
    clippy::expect_used,
    reason = "test-helper; vendored schemas are validated at copy-in time"
)]
fn validator(raw_schema: &str) -> Validator {
    let schema_value: Value = serde_json::from_str(raw_schema).expect("vendored schema is JSON");
    jsonschema::draft7::new(&schema_value).expect("vendored schema is valid Draft 07")
}

fn assert_valid(validator: &Validator, instance: &Value) {
    let pretty = serde_json::to_string_pretty(instance).unwrap_or_default();
    assert!(
        validator.is_valid(instance),
        "instance failed schema validation:\n  errors: {:?}\n  instance: {pretty}",
        validator.iter_errors(instance).collect::<Vec<_>>()
    );
}

// =============================================================================
// gen-ai-input-messages.json
// =============================================================================

#[test]
fn input_messages_simple_text() {
    let messages: GenAiInputMessages = vec![GenAiInputMessage {
        role: GenAiKnownRole::User.into(),
        parts: vec![GenAiPart::Text {
            content: "What's the weather in Paris?".into(),
        }],
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn input_messages_with_tool_call_and_response() {
    // Mirrors the spec example: user → assistant tool_call → tool tool_call_response.
    let messages: GenAiInputMessages = vec![
        GenAiInputMessage {
            role: GenAiKnownRole::User.into(),
            parts: vec![GenAiPart::Text {
                content: "Weather in Paris?".into(),
            }],
            name: None,
        },
        GenAiInputMessage {
            role: GenAiKnownRole::Assistant.into(),
            parts: vec![GenAiPart::ToolCall {
                id: Some("call_VSPygqKTWdrhaFErNvMV18Yl".into()),
                name: "get_weather".into(),
                arguments: json!({"location": "Paris"}),
            }],
            name: None,
        },
        GenAiInputMessage {
            role: GenAiKnownRole::Tool.into(),
            parts: vec![GenAiPart::ToolCallResponse {
                id: Some("call_VSPygqKTWdrhaFErNvMV18Yl".into()),
                response: json!("rainy, 57°F"),
            }],
            name: None,
        },
    ];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn input_messages_with_blob_uri_file() {
    let messages: GenAiInputMessages = vec![GenAiInputMessage {
        role: GenAiKnownRole::User.into(),
        parts: vec![
            GenAiPart::Blob {
                modality: GenAiKnownModality::Image.into(),
                mime_type: Some("image/png".into()),
                content: "iVBORw0KGgoAAAANSUhEUg==".into(),
            },
            GenAiPart::Uri {
                modality: GenAiKnownModality::Audio.into(),
                mime_type: Some("audio/mpeg".into()),
                uri: "https://example.com/clip.mp3".into(),
            },
            GenAiPart::File {
                modality: GenAiKnownModality::Video.into(),
                mime_type: None,
                file_id: "file_abc123".into(),
            },
        ],
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn input_messages_with_reasoning() {
    let messages: GenAiInputMessages = vec![GenAiInputMessage {
        role: GenAiKnownRole::Assistant.into(),
        parts: vec![GenAiPart::Reasoning {
            content: "The user is asking about Paris weather...".into(),
        }],
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn input_messages_with_nanogateway_unknown_part() {
    // The spec's `GenericPart` accepts any `type` string, so our custom
    // `nanogateway.unknown` part validates as a generic part.
    let messages: GenAiInputMessages = vec![GenAiInputMessage {
        role: GenAiKnownRole::User.into(),
        parts: vec![GenAiPart::NanogatewayUnknown {
            content: json!({"raw": "provider-specific block"}),
        }],
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn input_messages_with_arbitrary_generic_part_round_trips() {
    // An inbound part with an arbitrary `type` string deserializes into the
    // catch-all `Generic` variant (matching the schema's `GenericPart`) and
    // round-trips losslessly.
    let raw = json!([
        {
            "role": "user",
            "parts": [{"type": "provider_block", "foo": 1, "bar": "baz"}]
        }
    ]);
    let messages: GenAiInputMessages = serde_json::from_value(raw.clone()).unwrap();
    assert!(matches!(messages[0].parts[0], GenAiPart::Generic { .. }));
    let back = serde_json::to_value(&messages).unwrap();
    assert_eq!(back, raw);
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &back);
}

#[test]
fn input_messages_with_custom_role() {
    let messages: GenAiInputMessages = vec![GenAiInputMessage {
        role: nanogateway_genai_types::GenAiRole::Custom("developer".into()),
        parts: vec![GenAiPart::Text {
            content: "system-ish thing".into(),
        }],
        name: Some("dev-1".into()),
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(INPUT_MESSAGES_SCHEMA), &value);
}

// =============================================================================
// gen-ai-output-messages.json
// =============================================================================

#[test]
fn output_messages_simple_text_with_finish_reason() {
    let messages: GenAiOutputMessages = vec![GenAiOutputMessage {
        role: GenAiKnownRole::Assistant.into(),
        parts: vec![GenAiPart::Text {
            content: "The weather in Paris is currently rainy with a temperature of 57°F.".into(),
        }],
        finish_reason: GenAiKnownFinishReason::Stop.into(),
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(OUTPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn output_messages_with_tool_call_and_finish_reason() {
    let messages: GenAiOutputMessages = vec![GenAiOutputMessage {
        role: GenAiKnownRole::Assistant.into(),
        parts: vec![GenAiPart::ToolCall {
            id: Some("call_1".into()),
            name: "get_weather".into(),
            arguments: json!({"city": "Paris"}),
        }],
        finish_reason: GenAiKnownFinishReason::ToolCall.into(),
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(OUTPUT_MESSAGES_SCHEMA), &value);
}

#[test]
fn output_messages_with_custom_finish_reason() {
    let messages: GenAiOutputMessages = vec![GenAiOutputMessage {
        role: GenAiKnownRole::Assistant.into(),
        parts: vec![GenAiPart::Text {
            content: "...".into(),
        }],
        finish_reason: GenAiFinishReason::Custom("max_steps".into()),
        name: None,
    }];
    let value = serde_json::to_value(&messages).unwrap();
    assert_valid(&validator(OUTPUT_MESSAGES_SCHEMA), &value);
}

// =============================================================================
// gen-ai-system-instructions.json
// =============================================================================

#[test]
fn system_instructions_simple_text() {
    let instructions: GenAiSystemInstructions = vec![GenAiPart::Text {
        content: "You are a language translator.".into(),
    }];
    let value = serde_json::to_value(&instructions).unwrap();
    assert_valid(&validator(SYSTEM_INSTRUCTIONS_SCHEMA), &value);
}

#[test]
fn system_instructions_multiple_parts() {
    let instructions: GenAiSystemInstructions = vec![
        GenAiPart::Text {
            content: "You are a language translator.".into(),
        },
        GenAiPart::Text {
            content: "Your mission is to translate text in English to French.".into(),
        },
    ];
    let value = serde_json::to_value(&instructions).unwrap();
    assert_valid(&validator(SYSTEM_INSTRUCTIONS_SCHEMA), &value);
}

// =============================================================================
// gen-ai-tool-definitions.json
// =============================================================================

#[test]
fn tool_definitions_function_minimal() {
    let tools: GenAiToolDefinitions = vec![GenAiToolDefinition::Function {
        name: "get_weather".into(),
        description: None,
        parameters: None,
    }];
    let value = serde_json::to_value(&tools).unwrap();
    assert_valid(&validator(TOOL_DEFINITIONS_SCHEMA), &value);
}

#[test]
fn tool_definitions_generic_round_trips() {
    // Spec defines `GenericToolDefinition` (any `type` + `name`) alongside
    // `FunctionToolDefinition`; verify a non-function tool round-trips and
    // validates against the schema.
    let raw = json!([
        {"type": "retriever", "name": "search", "config": {"k": 5}}
    ]);
    let tools: GenAiToolDefinitions = serde_json::from_value(raw.clone()).unwrap();
    assert!(matches!(tools[0], GenAiToolDefinition::Generic { .. }));
    let back = serde_json::to_value(&tools).unwrap();
    assert_eq!(back, raw);
    assert_valid(&validator(TOOL_DEFINITIONS_SCHEMA), &back);
}

#[test]
fn tool_definitions_function_with_parameters() {
    let tools: GenAiToolDefinitions = vec![GenAiToolDefinition::Function {
        name: "get_current_weather".into(),
        description: Some("Get the current weather in a given location".into()),
        parameters: Some(json!({
            "type": "object",
            "properties": {
                "location": {
                    "type": "string",
                    "description": "The city and state, e.g. San Francisco, CA"
                },
                "unit": {
                    "type": "string",
                    "enum": ["celsius", "fahrenheit"]
                }
            },
            "required": ["location", "unit"]
        })),
    }];
    let value = serde_json::to_value(&tools).unwrap();
    assert_valid(&validator(TOOL_DEFINITIONS_SCHEMA), &value);
}
