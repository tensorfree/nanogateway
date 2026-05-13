//! Rule-scope matching and canonical bucket-key serialization.
//!
//! The rate limiter evaluates each request against every configured rule.
//! For a rule's `scope` array to match, *every* scope entry must be satisfied
//! by the request. When a scope uses `tensorzero::each`, the matched concrete
//! value flows into the bucket key — so different concrete values (e.g.
//! different api keys) yield different buckets under the same rule.
//!
//! The bucket key is the unit of storage: one key per
//! `(rule_name, resource, interval, resolved_scope)`. Keys are stable across
//! restarts so balance carries over when the operator tweaks
//! `capacity` / `refill_rate`. Renaming a rule, changing its interval, or
//! changing its scope shape produces a new key — see the plan in
//! `~/.claude/plans/i-want-to-implement-serene-abelson.md` for the full
//! edit-semantics rationale.

use crate::error::RateLimitError;
use nanogateway_config::{
    ApiKeyValue, Interval, LiteralOrRegex, RateLimitingScope, Resource, SpecialRouteKind, TagValue,
    WorkspaceValue,
};
use serde::Serialize;
use std::collections::HashMap;

pub const KEY_PREFIX: &str = "nanogateway_rl";

/// The slice of request state needed for scope matching. Borrowed for the
/// life of one pre-check call; never stored.
#[derive(Debug, Clone)]
pub struct ScopeInfo<'a> {
    /// Workspace as resolved from auth, or "tensorzero::unauthenticated" for anonymous traffic.
    pub workspace: &'a str,
    /// Public id of the API key on the request, if any.
    pub api_key_public_id: Option<&'a str>,
    /// Tags attached to the request (header- or extension-sourced).
    pub tags: &'a HashMap<String, String>,
    /// Upstream provider name (e.g. `"openai"`).
    pub provider: &'a str,
    /// Model identifier as extracted from the request, if any.
    pub model: Option<&'a str>,
    /// The matched [`SpecialRouteKind`], if the request hit a special route.
    pub special_route: Option<SpecialRouteKind>,
    /// Full request path (e.g. `"/v1/chat/completions"`).
    pub route_path: &'a str,
}

/// Resolved scope entries for a matched rule. The vec is sorted by
/// [`ResolvedScopeEntry::sort_key`] so two requests that match the same
/// effective scope serialize to the same bucket key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ResolvedScope {
    pub entries: Vec<ResolvedScopeEntry>,
}

/// One element of a resolved scope. The tag variant uses `value = None`
/// for `tensorzero::total` (all values share one bucket) and `Some(...)` for
/// either a concrete tag value or a `tensorzero::each` match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum ResolvedScopeEntry {
    Tag {
        key: String,
        value: Option<String>,
    },
    Workspace {
        value: String,
    },
    ApiKey {
        value: String,
    },
    Provider {
        provider: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    SpecialRoute {
        value: SpecialRouteKind,
    },
    CustomRoute {
        value: String,
    },
}

impl ResolvedScopeEntry {
    /// Tuple used to canonicalize ordering: scope kind first, then tag key
    /// for tie-breaking among `Tag` entries (which can legitimately appear
    /// multiple times in one rule).
    fn sort_key(&self) -> (u8, &str) {
        match self {
            ResolvedScopeEntry::Tag { key, .. } => (0, key.as_str()),
            ResolvedScopeEntry::Workspace { .. } => (1, ""),
            ResolvedScopeEntry::ApiKey { .. } => (2, ""),
            ResolvedScopeEntry::Provider { .. } => (3, ""),
            ResolvedScopeEntry::SpecialRoute { .. } => (4, ""),
            ResolvedScopeEntry::CustomRoute { .. } => (5, ""),
        }
    }
}

/// Try to match every scope in `rule_scope` against `info`. Returns
/// `Ok(None)` as soon as any scope fails to match. On success, returns a
/// [`ResolvedScope`] whose entries are sorted into canonical order. Returns
/// `Err` when a scope requires authentication context the request lacks —
/// the fail-closed path that should not be reached if config validation ran.
pub fn resolve_rule_scope(
    rule_name: &str,
    rule_scope: &[RateLimitingScope],
    info: &ScopeInfo,
) -> Result<Option<ResolvedScope>, RateLimitError> {
    let mut entries = Vec::with_capacity(rule_scope.len());
    for s in rule_scope {
        match resolve_one(rule_name, s, info)? {
            Some(entry) => entries.push(entry),
            None => return Ok(None),
        }
    }
    entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    Ok(Some(ResolvedScope { entries }))
}

fn resolve_one(
    rule_name: &str,
    s: &RateLimitingScope,
    info: &ScopeInfo,
) -> Result<Option<ResolvedScopeEntry>, RateLimitError> {
    Ok(match s {
        RateLimitingScope::Tag { tag_key, tag_value } => match tag_value {
            TagValue::Concrete(v) => {
                let Some(actual) = info.tags.get(tag_key) else {
                    return Ok(None);
                };
                (actual == v).then(|| ResolvedScopeEntry::Tag {
                    key: tag_key.clone(),
                    value: Some(actual.clone()),
                })
            }
            TagValue::Each => {
                let Some(actual) = info.tags.get(tag_key) else {
                    return Ok(None);
                };
                Some(ResolvedScopeEntry::Tag {
                    key: tag_key.clone(),
                    value: Some(actual.clone()),
                })
            }
            TagValue::Total => {
                // ::total still requires the tag to be present; without it
                // the rule is logically "scoped to requests carrying this
                // tag, all collapsed into one bucket."
                if info.tags.get(tag_key).is_none() {
                    return Ok(None);
                }
                Some(ResolvedScopeEntry::Tag {
                    key: tag_key.clone(),
                    value: None,
                })
            }
        },
        RateLimitingScope::Workspace { workspace } => match workspace {
            WorkspaceValue::Concrete(v) => {
                (info.workspace == v).then(|| ResolvedScopeEntry::Workspace {
                    value: info.workspace.to_owned(),
                })
            }
            WorkspaceValue::Each => Some(ResolvedScopeEntry::Workspace {
                value: info.workspace.to_owned(),
            }),
        },
        RateLimitingScope::ApiKey { api_key_public_id } => {
            // Unauthenticated requests must NOT silently bypass an api_key
            // scope. `RateLimitingConfig::validate` rejects this combination
            // at startup; if we get here at runtime, fail closed.
            let Some(actual) = info.api_key_public_id else {
                return Err(RateLimitError::MissingApiKeyForScope(rule_name.to_owned()));
            };
            match api_key_public_id {
                ApiKeyValue::Concrete(v) => (actual == v).then(|| ResolvedScopeEntry::ApiKey {
                    value: actual.to_owned(),
                }),
                ApiKeyValue::Each => Some(ResolvedScopeEntry::ApiKey {
                    value: actual.to_owned(),
                }),
            }
        }
        RateLimitingScope::Provider { provider, model } => {
            if info.provider != provider {
                return Ok(None);
            }
            match model {
                None => Some(ResolvedScopeEntry::Provider {
                    provider: provider.clone(),
                    model: None,
                }),
                Some(m) => (info.model == Some(m.as_str())).then(|| ResolvedScopeEntry::Provider {
                    provider: provider.clone(),
                    model: Some(m.clone()),
                }),
            }
        }
        RateLimitingScope::SpecialRoute { special_route } => (info.special_route
            == Some(*special_route))
        .then_some(ResolvedScopeEntry::SpecialRoute {
            value: *special_route,
        }),
        RateLimitingScope::CustomRoute { custom_route } => custom_route
            .matches(info.route_path)
            .then(|| ResolvedScopeEntry::CustomRoute {
                value: pattern_id(custom_route),
            }),
    })
}

/// Canonical identifier for a `custom_route` pattern. Two rules with the
/// same pattern share the same bucket-key contribution; different patterns
/// (literal vs regex, different regex source) produce different ids.
fn pattern_id(pat: &LiteralOrRegex) -> String {
    pat.to_string()
}

/// Build the Valkey bucket key for a `(rule, resource, interval, scope)`
/// quadruple. The key is stable across restarts when the rule's
/// `capacity`/`refill_rate` change, but changes when the rule is renamed or
/// the scope shape is modified.
///
/// Serialization is infallible in practice — `ResolvedScopeEntry` is a tree
/// of owned strings and well-known enums — but the error is surfaced rather
/// than panicked on so callers fail closed cleanly if that ever changes.
pub fn bucket_key(
    rule_name: &str,
    resource: Resource,
    interval: Interval,
    scope: &ResolvedScope,
) -> Result<String, serde_json::Error> {
    let scope_json = serde_json::to_string(scope)?;
    Ok(format!(
        "{KEY_PREFIX}:{rule_name}:{r}:{i}:{scope_json}",
        r = resource.as_str(),
        i = interval.as_str(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanogateway_config::{ApiKeyValue, TagValue, WorkspaceValue};

    fn info<'a>(workspace: &'a str, tags: &'a HashMap<String, String>) -> ScopeInfo<'a> {
        ScopeInfo {
            workspace,
            api_key_public_id: None,
            tags,
            provider: "openai",
            model: Some("gpt-5"),
            special_route: Some(SpecialRouteKind::OpenaiV1ChatCompletions),
            route_path: "/v1/chat/completions",
        }
    }

    #[test]
    fn empty_scope_matches_anything() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let resolved = resolve_rule_scope("r", &[], &i)
            .expect("ok")
            .expect("empty scope matches");
        assert!(resolved.entries.is_empty());
    }

    #[test]
    fn workspace_concrete_match() {
        let tags = HashMap::new();
        let i = info("prod", &tags);
        let scope = [RateLimitingScope::Workspace {
            workspace: WorkspaceValue::Concrete("prod".into()),
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::Workspace {
                value: "prod".into()
            }]
        );
    }

    #[test]
    fn workspace_concrete_mismatch() {
        let tags = HashMap::new();
        let i = info("dev", &tags);
        let scope = [RateLimitingScope::Workspace {
            workspace: WorkspaceValue::Concrete("prod".into()),
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_none());
    }

    #[test]
    fn workspace_each_resolves_to_request_value() {
        let tags = HashMap::new();
        let i = info("tenant_abc", &tags);
        let scope = [RateLimitingScope::Workspace {
            workspace: WorkspaceValue::Each,
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::Workspace {
                value: "tenant_abc".into()
            }]
        );
    }

    #[test]
    fn api_key_scope_on_anonymous_request_fails_closed() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        // No api_key on request; api_key scope cannot resolve. With startup
        // validation this should be unreachable, so the runtime guard
        // returns a fail-closed error rather than silently skipping.
        let scope = [RateLimitingScope::ApiKey {
            api_key_public_id: ApiKeyValue::Each,
        }];
        let err = resolve_rule_scope("my_rule", &scope, &i).expect_err("fail closed");
        match err {
            RateLimitError::MissingApiKeyForScope(rule) => assert_eq!(rule, "my_rule"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn api_key_concrete_mismatch_on_anonymous_still_fails_closed() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let scope = [RateLimitingScope::ApiKey {
            api_key_public_id: ApiKeyValue::Concrete("pk_xyz".into()),
        }];
        let err = resolve_rule_scope("my_rule", &scope, &i).expect_err("fail closed");
        assert!(matches!(err, RateLimitError::MissingApiKeyForScope(_)));
    }

    #[test]
    fn api_key_each_with_key() {
        let tags = HashMap::new();
        let mut i = info("default", &tags);
        i.api_key_public_id = Some("pk_abc");
        let scope = [RateLimitingScope::ApiKey {
            api_key_public_id: ApiKeyValue::Each,
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::ApiKey {
                value: "pk_abc".into()
            }]
        );
    }

    #[test]
    fn tag_concrete_match_and_mismatch() {
        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        let i = info("default", &tags);

        let ok = [RateLimitingScope::Tag {
            tag_key: "user_id".into(),
            tag_value: TagValue::Concrete("alice".into()),
        }];
        assert!(resolve_rule_scope("r", &ok, &i).expect("ok").is_some());

        let bad = [RateLimitingScope::Tag {
            tag_key: "user_id".into(),
            tag_value: TagValue::Concrete("bob".into()),
        }];
        assert!(resolve_rule_scope("r", &bad, &i).expect("ok").is_none());
    }

    #[test]
    fn tag_each_per_value_buckets() {
        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        let i = info("default", &tags);
        let scope = [RateLimitingScope::Tag {
            tag_key: "user_id".into(),
            tag_value: TagValue::Each,
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::Tag {
                key: "user_id".into(),
                value: Some("alice".into()),
            }]
        );
    }

    #[test]
    fn tag_total_collapses_to_single_bucket() {
        let mut tags = HashMap::new();
        tags.insert("feature".into(), "alpha".into());
        let i = info("default", &tags);
        let scope = [RateLimitingScope::Tag {
            tag_key: "feature".into(),
            tag_value: TagValue::Total,
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::Tag {
                key: "feature".into(),
                value: None,
            }]
        );
    }

    #[test]
    fn tag_total_requires_tag_present() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let scope = [RateLimitingScope::Tag {
            tag_key: "feature".into(),
            tag_value: TagValue::Total,
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_none());
    }

    #[test]
    fn provider_only_match() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let scope = [RateLimitingScope::Provider {
            provider: "openai".into(),
            model: None,
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_some());
    }

    #[test]
    fn provider_with_model_match() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let scope = [RateLimitingScope::Provider {
            provider: "openai".into(),
            model: Some("gpt-5".into()),
        }];
        let resolved = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        assert_eq!(
            resolved.entries,
            vec![ResolvedScopeEntry::Provider {
                provider: "openai".into(),
                model: Some("gpt-5".into()),
            }]
        );
    }

    #[test]
    fn provider_with_wrong_model_mismatch() {
        let tags = HashMap::new();
        let mut i = info("default", &tags);
        i.model = Some("gpt-4");
        let scope = [RateLimitingScope::Provider {
            provider: "openai".into(),
            model: Some("gpt-5".into()),
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_none());
    }

    #[test]
    fn special_route_match() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let scope = [RateLimitingScope::SpecialRoute {
            special_route: SpecialRouteKind::OpenaiV1ChatCompletions,
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_some());
    }

    #[test]
    fn special_route_mismatch() {
        let tags = HashMap::new();
        let mut i = info("default", &tags);
        i.special_route = None;
        let scope = [RateLimitingScope::SpecialRoute {
            special_route: SpecialRouteKind::OpenaiV1ChatCompletions,
        }];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_none());
    }

    #[test]
    fn custom_route_literal_and_regex() {
        let tags = HashMap::new();
        let mut i = info("default", &tags);
        i.route_path = "/v1/embeddings";

        let lit = [RateLimitingScope::CustomRoute {
            custom_route: LiteralOrRegex::Literal("/v1/embeddings".into()),
        }];
        assert!(resolve_rule_scope("r", &lit, &i).expect("ok").is_some());

        let rx = [RateLimitingScope::CustomRoute {
            custom_route: LiteralOrRegex::regex("^/v1/.*").expect("valid"),
        }];
        assert!(resolve_rule_scope("r", &rx, &i).expect("ok").is_some());

        let no_match = [RateLimitingScope::CustomRoute {
            custom_route: LiteralOrRegex::Literal("/v1/chat/completions".into()),
        }];
        assert!(
            resolve_rule_scope("r", &no_match, &i)
                .expect("ok")
                .is_none()
        );
    }

    #[test]
    fn all_scopes_must_match_atomic() {
        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        let i = info("prod", &tags);

        // workspace matches, tag matches, but provider doesn't
        let scope = [
            RateLimitingScope::Workspace {
                workspace: WorkspaceValue::Concrete("prod".into()),
            },
            RateLimitingScope::Tag {
                tag_key: "user_id".into(),
                tag_value: TagValue::Each,
            },
            RateLimitingScope::Provider {
                provider: "anthropic".into(),
                model: None,
            },
        ];
        assert!(resolve_rule_scope("r", &scope, &i).expect("ok").is_none());
    }

    #[test]
    fn entries_canonically_sorted() {
        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        tags.insert("project".into(), "alpha".into());
        let i = info("prod", &tags);

        // Mix two tag keys plus workspace and provider in non-canonical order.
        let scope = [
            RateLimitingScope::Provider {
                provider: "openai".into(),
                model: None,
            },
            RateLimitingScope::Tag {
                tag_key: "user_id".into(),
                tag_value: TagValue::Each,
            },
            RateLimitingScope::Workspace {
                workspace: WorkspaceValue::Concrete("prod".into()),
            },
            RateLimitingScope::Tag {
                tag_key: "project".into(),
                tag_value: TagValue::Each,
            },
        ];
        let r = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        // Tag entries (kind=0) come first, sorted by key (project < user_id),
        // then Workspace (kind=1), then Provider (kind=3).
        let labels: Vec<_> = r
            .entries
            .iter()
            .map(|e| match e {
                ResolvedScopeEntry::Tag { key, .. } => format!("tag:{key}"),
                ResolvedScopeEntry::Workspace { .. } => "workspace".into(),
                ResolvedScopeEntry::Provider { .. } => "provider".into(),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            labels,
            vec!["tag:project", "tag:user_id", "workspace", "provider"]
        );
    }

    #[test]
    fn bucket_key_is_stable() {
        let mut tags = HashMap::new();
        tags.insert("user_id".into(), "alice".into());
        let i = info("prod", &tags);
        let scope = [
            RateLimitingScope::Workspace {
                workspace: WorkspaceValue::Each,
            },
            RateLimitingScope::Tag {
                tag_key: "user_id".into(),
                tag_value: TagValue::Each,
            },
        ];
        let r = resolve_rule_scope("r", &scope, &i)
            .expect("ok")
            .expect("match");
        let k1 =
            bucket_key("my_rule", Resource::Requests, Interval::Minute, &r).expect("serialize");
        let k2 =
            bucket_key("my_rule", Resource::Requests, Interval::Minute, &r).expect("serialize");
        assert_eq!(k1, k2);
        assert!(k1.starts_with("nanogateway_rl:my_rule:requests:minute:"));
    }

    #[test]
    fn bucket_key_differs_when_scope_value_differs() {
        let mut tags_a = HashMap::new();
        tags_a.insert("user_id".into(), "alice".into());
        let mut tags_b = HashMap::new();
        tags_b.insert("user_id".into(), "bob".into());

        let ia = info("default", &tags_a);
        let ib = info("default", &tags_b);
        let scope = [RateLimitingScope::Tag {
            tag_key: "user_id".into(),
            tag_value: TagValue::Each,
        }];
        let ra = resolve_rule_scope("r", &scope, &ia)
            .expect("ok")
            .expect("match");
        let rb = resolve_rule_scope("r", &scope, &ib)
            .expect("ok")
            .expect("match");
        let ka = bucket_key("r", Resource::Requests, Interval::Minute, &ra).expect("serialize");
        let kb = bucket_key("r", Resource::Requests, Interval::Minute, &rb).expect("serialize");
        assert_ne!(ka, kb);
    }

    #[test]
    fn bucket_key_same_for_total_regardless_of_value() {
        let mut tags_a = HashMap::new();
        tags_a.insert("feature".into(), "alpha".into());
        let mut tags_b = HashMap::new();
        tags_b.insert("feature".into(), "beta".into());
        let ia = info("default", &tags_a);
        let ib = info("default", &tags_b);
        let scope = [RateLimitingScope::Tag {
            tag_key: "feature".into(),
            tag_value: TagValue::Total,
        }];
        let ra = resolve_rule_scope("r", &scope, &ia)
            .expect("ok")
            .expect("match");
        let rb = resolve_rule_scope("r", &scope, &ib)
            .expect("ok")
            .expect("match");
        assert_eq!(
            bucket_key("r", Resource::Requests, Interval::Minute, &ra).expect("serialize"),
            bucket_key("r", Resource::Requests, Interval::Minute, &rb).expect("serialize"),
        );
    }

    #[test]
    fn bucket_key_differs_when_rule_or_resource_or_interval_differs() {
        let tags = HashMap::new();
        let i = info("default", &tags);
        let r = resolve_rule_scope("r", &[], &i)
            .expect("ok")
            .expect("match");
        let k1 = bucket_key("rule_a", Resource::Requests, Interval::Minute, &r).expect("serialize");
        let k2 = bucket_key("rule_b", Resource::Requests, Interval::Minute, &r).expect("serialize");
        let k3 = bucket_key("rule_a", Resource::Tokens, Interval::Minute, &r).expect("serialize");
        let k4 = bucket_key("rule_a", Resource::Requests, Interval::Hour, &r).expect("serialize");
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }
}
