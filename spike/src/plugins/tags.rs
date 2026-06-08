//! Tags — the `tags` plugin (Chapter 18): advisory cost-attribution labels off the request.
//!
//! Per `cost-and-usage.md`, tags are **client-supplied, advisory** labels (team, env, feature) —
//! distinct from the bounded-cardinality audit *dimensions*: tags are unbounded and untrusted, so
//! they ride as a feature value for attribution, never as a governance key. The plugin reads one
//! header (`x-tz-tags: team=payments,env=prod`), parses it into a named `RequestTags`, and puts it
//! on the OPEN `Extensions` map — the same seam `usage`/`pricing` use, so it's assertable the
//! generic way (`extension: { kind: "tags.value/v1", value: {…} }`) and readable by `usage`/`audit`
//! downstream. A pure enricher: it never blocks. One plugin file; core frozen.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::core::runtime::action::{Action, ActionKind, ContextUpdate};
use crate::core::runtime::context::{ActionContext, ContextValue};
use crate::core::runtime::middleware::{Category, Middleware, Surface};
use crate::core::runtime::stage::Stage;
use crate::domain::names::{TagKey, TagValue};

/// Parsed advisory tags — a named type over the key→value map (never a naked `BTreeMap` at a call
/// site). Carried on the open `Extensions` seam as the `tags` feature's value.
#[derive(Debug, Clone, Default, serde::Serialize)]
struct RequestTags(BTreeMap<TagKey, TagValue>);

impl RequestTags {
    /// Parse `team=payments,env=prod` into tags. Advisory, so malformed pairs are skipped rather
    /// than rejected — a bad label never fails a call.
    fn parse(header: &str) -> Self {
        let mut tags = BTreeMap::new();
        for pair in header.split(',') {
            if let Some((k, v)) = pair.split_once('=') {
                let (k, v) = (k.trim(), v.trim());
                if !k.is_empty() && !v.is_empty() {
                    tags.insert(TagKey::new(k), TagValue::new(v));
                }
            }
        }
        Self(tags)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl ContextValue for RequestTags {
    fn kind(&self) -> &'static str {
        "tags.value/v1"
    }
    fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct TagsMiddleware;

#[async_trait]
impl Middleware for TagsMiddleware {
    fn name(&self) -> &'static str {
        "tags"
    }
    fn stage(&self) -> Stage {
        Stage::INGRESS // read the labels off the request as it arrives
    }
    fn surface(&self) -> Surface {
        Surface::Action // a pre-dispatch enricher (like `apikey`); it never rejects
    }
    fn category(&self) -> Category {
        Category::Enrichment
    }

    async fn run(&self, ctx: &ActionContext) -> Result<Vec<Action>> {
        let Some(header) = ctx.request.as_ref().and_then(|r| r.headers.get("x-tz-tags")) else {
            return Ok(vec![]); // no tags header → nothing to attribute
        };
        let tags = RequestTags::parse(header.0.as_str());
        if tags.is_empty() {
            return Ok(vec![]); // header present but no valid pairs → nothing to carry
        }
        Ok(vec![Action::gateway(ActionKind::Context(ContextUpdate::Extension(Arc::new(tags))), "tags")])
    }
}

/// Self-registration (F18). Stateless; presence-enabled by `[plugins.tags]`. Constant fingerprint.
pub fn register(r: &mut crate::plugins::PluginRegistry) {
    r.register(
        "tags",
        |_deps| Ok(crate::plugins::PluginParts::middleware(Arc::new(TagsMiddleware))),
        |_cfg| String::new(),
    );
}

inventory::submit! { crate::plugins::PluginRegistrar(register) }
