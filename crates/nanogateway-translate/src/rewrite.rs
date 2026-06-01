//! Primitive rewrites used by the `Identity` translator: substitute the
//! resolved model token into the inbound JSON body (body-based schemas) or
//! into the URL path (URL-based schemas).
//!
//! These were previously inlined into `nanogateway::strategy::dispatch_resolved`.
//! They now live behind the `Translator` trait so any future translator can
//! reuse the same primitives (or replace them).

use std::ops::Range;

use bytes::Bytes;

use crate::TranslateError;

/// Rewrite the `model` field in a parsed JSON body to `resolved` and
/// re-serialize. Returns the new bytes alongside the (now-mutated) `Value`
/// so the dispatcher can reuse it for OTel request parsing without
/// reparsing.
pub(crate) fn rewrite_body_model(
    mut parsed: serde_json::Value,
    resolved: &str,
) -> Result<(Bytes, serde_json::Value), TranslateError> {
    if let Some(slot) = parsed.get_mut("model") {
        *slot = serde_json::Value::String(resolved.to_owned());
    } else {
        return Err(TranslateError::MissingField("model"));
    }
    let bytes = serde_json::to_vec(&parsed)
        .map_err(|e| TranslateError::RequestShape(format!("re-serialize body: {e}")))?;
    Ok((Bytes::from(bytes), parsed))
}

/// Strip the `/v1/gateway/<schema>/` prefix from an inbound path, yielding
/// the upstream path the provider expects (e.g.
/// `/v1/gateway/openai/v1/chat/completions` → `/v1/chat/completions`).
/// Returns `None` if the path doesn't start with `/v1/gateway/<something>/`.
///
/// Public because the dispatcher in `nanogateway::strategy` calls it when
/// no translator emits a `path_override` (the Regex-route fallback). The
/// translate crate already owns the gateway URL convention via Identity's
/// path handling, so consolidating one canonical helper here avoids
/// drift.
pub fn strip_gateway_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/v1/gateway/")?;
    let slash_idx = rest.find('/')?;
    Some(rest[slash_idx..].to_owned())
}

/// Splice `resolved` into `path` at the byte `range` of the URL-captured
/// model token, returning the new path. Used to substitute the captured
/// model token (e.g. `openai::gpt-5`) with the resolved provider model
/// (e.g. `gpt-5`) for URL-based gateway schemas.
pub(crate) fn rewrite_url_model_in_path(
    path: &str,
    range: Range<usize>,
    resolved: &str,
) -> Option<String> {
    if range.start > range.end || range.end > path.len() {
        return None;
    }
    if !path.is_char_boundary(range.start) || !path.is_char_boundary(range.end) {
        return None;
    }
    let mut out = String::with_capacity(path.len() - (range.end - range.start) + resolved.len());
    out.push_str(&path[..range.start]);
    out.push_str(resolved);
    out.push_str(&path[range.end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_body_model_replaces_existing_field() {
        let parsed: serde_json::Value =
            serde_json::from_str(r#"{"model": "openai::gpt-5", "messages": []}"#).unwrap();
        let (bytes, new_parsed) = rewrite_body_model(parsed, "gpt-5-mini").expect("rewrites");
        assert_eq!(new_parsed["model"].as_str(), Some("gpt-5-mini"));
        let roundtrip: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(roundtrip["model"].as_str(), Some("gpt-5-mini"));
        // Untouched fields survive.
        assert_eq!(roundtrip["messages"], serde_json::json!([]));
    }

    #[test]
    fn rewrite_body_model_rejects_missing_field() {
        let parsed: serde_json::Value = serde_json::from_str(r#"{"messages": []}"#).unwrap();
        let err = rewrite_body_model(parsed, "gpt-5-mini").unwrap_err();
        assert!(matches!(err, TranslateError::MissingField("model")));
    }

    #[test]
    fn rewrite_url_model_replaces_provider_model_token() {
        let path = "/v1beta/models/openai::gpt-5:generateContent";
        let start = path
            .find("openai::gpt-5")
            .expect("token present in fixture");
        let range = start..start + "openai::gpt-5".len();
        let out = rewrite_url_model_in_path(path, range, "gpt-5-mini").expect("rewrites");
        assert_eq!(out, "/v1beta/models/gpt-5-mini:generateContent");
    }

    #[test]
    fn rewrite_url_model_preserves_path_around_token() {
        let path = "/v1/projects/p/locations/l/publishers/google/models/X:generateContent";
        let start = path.rfind('X').expect("token present in fixture");
        let range = start..start + 1;
        let out = rewrite_url_model_in_path(path, range, "gemini-2.0-flash").expect("rewrites");
        assert_eq!(
            out,
            "/v1/projects/p/locations/l/publishers/google/models/gemini-2.0-flash:generateContent",
        );
    }

    #[test]
    fn rewrite_url_model_returns_none_when_range_out_of_bounds() {
        let path = "/v1beta/models/foo:generateContent";
        assert!(rewrite_url_model_in_path(path, 0..path.len() + 1, "baz").is_none());
        let reversed = Range { start: 5, end: 3 };
        assert!(rewrite_url_model_in_path(path, reversed, "baz").is_none());
    }

    #[test]
    fn strip_gateway_prefix_body_based() {
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/openai/v1/chat/completions").as_deref(),
            Some("/v1/chat/completions"),
        );
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/anthropic/v1/messages").as_deref(),
            Some("/v1/messages"),
        );
    }

    #[test]
    fn strip_gateway_prefix_url_based() {
        assert_eq!(
            strip_gateway_prefix("/v1/gateway/google/v1beta/models/X:generateContent").as_deref(),
            Some("/v1beta/models/X:generateContent"),
        );
        assert_eq!(
            strip_gateway_prefix(
                "/v1/gateway/gcp_vertex/v1/projects/p/locations/l/publishers/g/models/X:generateContent"
            )
            .as_deref(),
            Some("/v1/projects/p/locations/l/publishers/g/models/X:generateContent"),
        );
    }

    #[test]
    fn strip_gateway_prefix_rejects_non_gateway() {
        assert!(strip_gateway_prefix("/v1/proxy/openai/v1/chat/completions").is_none());
        assert!(strip_gateway_prefix("/").is_none());
        assert!(strip_gateway_prefix("/v1/gateway/openai").is_none()); // no trailing path
    }
}
