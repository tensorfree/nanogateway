//! `[routing]` config section — named entries that resolve a client request
//! to one or more upstream attempts via a (recursive) strategy tree.
//!
//! v1 supports `request` (single attempt) and `fallback` (sequential targets).
//!
//! The schema kind an entry serves is **not** declared on the entry itself.
//! The inbound `kind_in` comes from the URL at request time; each leaf's
//! `kind_out` is derived from the resolved provider route. Whether the
//! `(kind_in, kind_out)` pair is supported is checked per-request against
//! the translator registry in `nanogateway-translate` — leaves of
//! differing kinds are accepted at config-load and rejected at the leaf
//! when no translator exists for the inbound pair.

use serde::Deserialize;
use std::collections::HashMap;

use crate::ProviderConfig;
use crate::gateway::GatewayConfig;
use crate::user_identifier::UserIdentifier;

const MAX_STRATEGY_DEPTH: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingEntry {
    /// Optional ceiling on the total time spent executing the strategy tree.
    /// Bounded above by `gateway.global_outbound_http_timeout_ms`.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    pub strategy: Strategy,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Strategy {
    Request(RequestStrategy),
    Fallback(FallbackStrategy),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestStrategy {
    pub provider: UserIdentifier,
    /// Identifies which of the provider's `special_routes` this leaf uses.
    /// Matched against [`crate::SpecialRoute::effective_name`] — either the
    /// snake_case `type` string (selects the default-named route of that
    /// type) or an explicit `name` field on a provider route.
    pub special_route: String,
    pub model: String,
    #[serde(default)]
    pub retries: usize,
    #[serde(default = "default_max_delay_s")]
    pub max_delay_s: f32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackStrategy {
    pub targets: Vec<Strategy>,
}

fn default_max_delay_s() -> f32 {
    10.0
}

/// Cross-field validation for the `[routing]` section. Catches:
/// - routing entry names that collide with provider names (shared namespace),
/// - `timeout_ms` exceeding `gateway.global_outbound_http_timeout_ms`
///   (which would silently truncate the routing budget at request time),
/// - `fallback` strategies with no targets,
/// - strategy trees deeper than `MAX_STRATEGY_DEPTH`,
/// - `request` leaves whose `(provider, special_route)` pair fails to resolve
///   to a single provider special route.
///
/// Does NOT check that leaves under one entry agree on `SpecialRouteKind`:
/// cross-schema translation is opt-in per `(kind_in, kind_out)` pair, and
/// the inbound `kind_in` is only known at request time, so coverage is
/// checked at the leaf against the translator registry rather than here.
pub fn validate_routing(
    gateway: &GatewayConfig,
    providers: &HashMap<UserIdentifier, ProviderConfig>,
    routing: &HashMap<UserIdentifier, RoutingEntry>,
) -> Result<(), String> {
    let global_timeout_ms = gateway.resolved_global_outbound_http_timeout_ms();
    for (entry_name, entry) in routing {
        if providers.contains_key(entry_name) {
            return Err(format!(
                "routing entry `{entry_name}` collides with a provider of the same name; \
                 routing entries and providers share the addressing namespace"
            ));
        }
        if let Some(entry_timeout_ms) = entry.timeout_ms
            && entry_timeout_ms > global_timeout_ms
        {
            return Err(format!(
                "routing entry `{entry_name}`: `timeout_ms = {entry_timeout_ms}` exceeds \
                 `gateway.global_outbound_http_timeout_ms = {global_timeout_ms}`; the \
                 gateway-wide timeout bounds the per-route budget, so the higher value \
                 would never take effect"
            ));
        }
        validate_strategy(entry_name, &entry.strategy, providers, 1)?;
    }
    Ok(())
}

fn validate_strategy(
    entry_name: &UserIdentifier,
    strategy: &Strategy,
    providers: &HashMap<UserIdentifier, ProviderConfig>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_STRATEGY_DEPTH {
        return Err(format!(
            "routing entry `{entry_name}`: strategy tree exceeds max depth {MAX_STRATEGY_DEPTH}"
        ));
    }
    match strategy {
        Strategy::Request(req) => {
            let provider = providers.get(&req.provider).ok_or_else(|| {
                format!(
                    "routing entry `{entry_name}` references provider `{}` which does not exist",
                    req.provider
                )
            })?;
            provider
                .special_routes
                .iter()
                .find(|sr| sr.effective_name() == req.special_route.as_str())
                .ok_or_else(|| {
                    format!(
                        "routing entry `{entry_name}` references provider `{}`'s special_route \
                         `{}`, but that provider has no special_route with that name",
                        req.provider, req.special_route,
                    )
                })?;
            // `max_delay_s` is only consumed when `retries > 0`. We still
            // require it to be a finite number (TOML accepts `inf`/`nan`,
            // which would later panic in `Duration::from_secs_f32`) and to
            // be at least 1.0s, matching the retry backoff's hard floor.
            if req.retries > 0 {
                if !req.max_delay_s.is_finite() {
                    return Err(format!(
                        "routing entry `{entry_name}`: `max_delay_s = {}` is not a finite \
                         number; set a positive finite value (seconds)",
                        req.max_delay_s,
                    ));
                }
                if req.max_delay_s < 1.0 {
                    return Err(format!(
                        "routing entry `{entry_name}`: `max_delay_s = {}` is below the \
                         minimum of 1.0s; the retry backoff floor is 1s, so a smaller cap \
                         would not take effect",
                        req.max_delay_s,
                    ));
                }
            }
        }
        Strategy::Fallback(fb) => {
            if fb.targets.is_empty() {
                return Err(format!(
                    "routing entry `{entry_name}`: `fallback` strategy must have at least one target"
                ));
            }
            for child in &fb.targets {
                validate_strategy(entry_name, child, providers, depth + 1)?;
            }
        }
    }
    Ok(())
}
