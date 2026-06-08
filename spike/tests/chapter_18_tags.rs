//! # Chapter 18 — Tags: advisory cost-attribution labels off the request
//!
//! The attribution sibling of `usage`/`pricing`. Per `cost-and-usage.md`, tags are
//! client-supplied advisory labels (team, env, feature) — unbounded and untrusted, so they ride as
//! a feature value for attribution, never as a governance key. The `tags` plugin parses one header
//! into a named `RequestTags` and puts it on the open `Extensions` seam, so it's asserted the SAME
//! generic way as any plugin value (`extension: { kind: "tags.value/v1", value: {…} }`). One plugin
//! file; core frozen.

use spike::scenarios::{execute, Drive, Upstream};

/// **Tags are parsed off the header and carried for attribution.** `x-tz-tags:
/// team=payments,env=prod` → a `tags.value/v1` value the post-effect plane (usage / audit) can read.
#[tokio::test]
async fn tags_are_parsed_and_carried() {
    let config = r#"
[providers.openai]

[plugins.tags]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { x-tz-tags: "team=payments,env=prod" }
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"hi"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension: { kind: "tags.value/v1", value: { team: payments, env: prod } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — the header is parsed and the value reads back across the wire.
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Malformed pairs are skipped, not rejected (advisory = lenient).** A header mixing a valid pair
/// with garbage (`team=payments,garbage,alsobad`) yields just the valid tag — tags are attribution,
/// never a governance key, so a bad label can't fail the call (and can't escalate). The valid pair
/// survives; the junk is dropped.
#[tokio::test]
async fn malformed_pairs_are_skipped_leniently() {
    let config = r#"
[providers.openai]

[plugins.tags]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  headers: { x-tz-tags: "team=payments,garbage,alsobad" }
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"hi"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  extension: { kind: "tags.value/v1", value: { team: payments } }
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **No tags header → no value, not an empty one.** Attribution is opt-in: absent the header, the
/// plugin is silent (no `tags.value/v1`), exactly like `usage` records nothing on a usage-less
/// answer.
#[tokio::test]
async fn no_header_means_no_tags_value() {
    let config = r#"
[providers.openai]

[plugins.tags]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/openai/v1/chat/completions
  body: '{"model":"gpt-5","messages":[]}'
upstream:
  status: 200
  body: '{"choices":[{"message":{"content":"hi"}}]}'
expect:
  forward: { host: api.openai.com, path: /v1/chat/completions }
  no_extension: "tags.value/v1"
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}
