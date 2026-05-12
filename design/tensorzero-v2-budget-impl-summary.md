# Hierarchical Budgets via CEL + State + Spend Ledger — Implementation Summary

> Reference for implementation. Scope: the budget plugin (`C-BUDGET`), how it composes with `StateBackend` and `CelEvaluator`, and where it differs from rate limiting.
>
> Read `tensorzero-v2-ratelimit-impl-summary.md` first. This document assumes that context and emphasizes what's different about budgets.

---

## Status: Proposal, not yet implemented — May 2026

**This document is a proposal, not a finalized spec, and there is no
implementation yet.** The design here builds on the plugin-trait
proposal and the rate-limit proposal; it should be reviewed in that
context. The `feat/plugin-seam-ratelimit` demo branch does not
contain a budget plugin — only the framework pieces a future budget
plugin would build on.

A budget plugin is the natural **next "example"** in the framework-
design exercise (Roberts & Johnson, *Evolving Frameworks*, PLoP
1996 — see `why-plugin-seam.md` Appendix A). The cross-plugin
coordination doc (`cross-plugin-coordination.md`) identifies budget
as the use case that would force `Phase::OnError` into the trait
(for releasing reservations on errored requests), and the two-phase
reserve/commit/release pattern is one of the most demanding cross-
plugin scenarios in the catalog. Building this plugin would
pressure-test the trait shape on a meaningfully different axis from
rate-limit; the design here is the spec the spike would be built
against.

What *is* in place that a budget plugin would build on:
- `StateBackend` trait + `RedisStateBackend` (multi-pod state, the substrate budgets need).
- `Phase::OnResponseEnd` (where budget reconciliation runs after the actual cost is known).
- `RequestCtx::tags` and the pricing plugin's `cost.usd` tag (the input a budget plugin would consume to update spend).
- `CelEvaluator` (for budget-rule expressions, same as rate limits).

What's missing for a real implementation:
- The `SpendLedger` capability this doc references (would need to be added to `RequestCtx` or supplied via a separate trait).
- The two-phase reservation/commit/release pattern described here — depends on `Phase::OnError`, which isn't implemented yet (see the plugin-trait status block).
- The hierarchical budget aggregation logic (org → workspace → app → user).
- Soft/hard threshold policy and auto-downgrade actions.

Budget is the natural next plugin to build after rate-limit — most of the framework pieces it needs are already in place. This doc remains the target.

---

## How budgets differ from rate limits

Rate limits and budgets look superficially similar — both involve "counter against a threshold" — but the requirements diverge in ways that drive different implementations.

| Concern | Rate limit (`C-RATE`) | Budget (`C-BUDGET`) |
|---|---|---|
| Reset semantics | TTL-driven, automatic (e.g., every 1m, 1h) | Calendar-driven, explicit (monthly, weekly, per fiscal period) |
| Aggregation | Flat per key | Hierarchical (org → team → user) with rollup |
| Source of truth | Fast store only | Fast store (snapshot) + ClickHouse (canonical spend ledger) |
| Measurement | Pre-flight estimate is fine | Must reconcile with actual cost post-response |
| Action on exceeded | Block, downgrade, log | Block, downgrade, alert, soft-warn |
| Latency budget | <100μs per check | <100μs per check (same) |
| Consistency | Eventually consistent, slight overshoot acceptable | Eventually consistent, slight overshoot acceptable, but spend ledger is canonical |
| Historical reporting | Not required | Required (dashboards, chargeback) |

The big architectural distinctions:

1. **Hierarchy matters.** A request from `user=alice, team=ios, org=mobile-apps` must consult three budgets (alice's, ios's, mobile-apps's), apply the most restrictive, and update all three.
2. **Two-phase cost commitment.** Pre-request we have an estimate (max_tokens × estimated $/token). Post-response we have actuals. The budget plugin must reconcile.
3. **Spend ledger is the truth.** The fast store holds running snapshots for the CP-RT decision; ClickHouse holds the canonical, queryable, auditable spend record. Reconciliation between them is part of the plugin's job.

---

## The composition

Same pattern as rate limiting: plugin owns state, CEL expresses policy, plugin acts on the decision. With added pieces:

- **`StateBackend`** — fast-store snapshots of current-period spend per (tenant, hierarchy-level, optional tag-combo)
- **`CelEvaluator`** — expresses thresholds, downgrade rules, alert conditions
- **`SpendLedger`** (a Tier 2 plugin or framework capability — TBD where it lives, see §) — writes to ClickHouse on every request, queried for chargeback
- **`PricingProvider`** (framework capability) — looks up $/token for the model in use, hot-reloadable

The plugin's three responsibilities, in order:

1. **Pre-request budget check** — fetch snapshots, evaluate CEL thresholds, decide allow/downgrade/block.
2. **Pre-request reservation** — atomically increment the fast-store snapshot by the estimated cost.
3. **Post-response reconciliation** — once actual usage is known, write the canonical row to ClickHouse and adjust the fast-store snapshot by `(actual_cost - estimated_cost)`.

---

## Budget hierarchy semantics

Three things determine which budgets apply to a request:

**The identity chain.** Every request resolves to `(tenant, org, team, user_or_app)`. Budgets can be defined at any level in this chain; the plugin walks the chain and consults all applicable budgets.

**The tag-based scope.** Beyond the hierarchy, budgets can be defined by tag combination (`feature=customer-chat`, `cost_center=CC-12345`). These are orthogonal to the hierarchy and are consulted in addition.

**The most-restrictive wins.** If a request would exceed any applicable budget, the most-restrictive action applies. If the org budget says "downgrade" and the user budget says "block," the request is blocked.

### Inheritance rules

When a hierarchy level has no budget set, inheritance behavior is configurable per tenant:

- **`isolated`** — no inheritance. Levels without explicit budgets are unconstrained. (Default; safest semantically.)
- **`share_parent`** — children share the parent's budget without sub-allocation. Whoever spends first wins. (Dangerous at scale; document the trap.)
- **`allocate`** — parent's budget is allocated across children explicitly. Requires the parent to declare child allocations. (Most operationally rigorous.)

`isolated` is the recommended default. `allocate` is the recommended pattern for large enterprises. `share_parent` is a footgun and should require explicit opt-in.

---

## Two-phase cost commitment

The hardest correctness issue in the budget plugin. The sequence:

```
Pre-request:
  1. Estimate cost from request: estimated_cost = f(model, prompt_tokens, max_tokens)
  2. Fetch budget snapshots for all applicable budgets
  3. For each: would (current + estimated_cost) exceed the limit?
     - Yes → apply most-restrictive action
     - No → continue
  4. For each: atomically incr_by(snapshot_key, estimated_cost)
  5. Allow request to proceed

Post-response (plugin chain runs `on_response`):
  6. Compute actual_cost from response usage
  7. delta = actual_cost - estimated_cost (can be positive or negative)
  8. For each budget: atomically incr_by(snapshot_key, delta)
  9. Write canonical spend ledger entry to ClickHouse: (timestamp, identity, tags, cost, model, ...)
```

### What can go wrong

**Request fails mid-flight (upstream 5xx, network error).** We've reserved `estimated_cost` but no `actual_cost` arrives. The reservation must be released. Implementation: `on_error` hook decrements by `-estimated_cost`.

**Pod dies between pre-request and post-response.** The reservation is lost; spend snapshot is overstated by `estimated_cost`. Two mitigations: (a) reservations carry a TTL slightly longer than the max expected request duration (5 minutes?), so abandoned reservations expire; (b) periodic reconciliation job compares fast-store snapshots against ClickHouse aggregates and corrects drift.

**Pricing changes between request and reconciliation.** Pricing is versioned with effective-from timestamps. Cost calculation uses the version in effect at request time, not query time. (Per R-C5 in the reference doc.)

**Actual cost much larger than estimate.** Customer asks for `max_tokens=100`, model produces 100 tokens, cost is small. Customer asks for `max_tokens=100000`, model produces 100000, cost is large. Estimates should be based on `max_tokens` (worst case), not heuristic averages, for safety.

**Streaming responses.** Cost accumulates over the streaming response. Implementation: emit incremental cost updates as chunks arrive, finalize on stream completion. Alternatively (simpler): finalize cost only when stream ends, accept that mid-stream the snapshot is stale by up to one streaming response's worth. The simpler version is usually fine.

---

## The plugin shape

### Trait implementation

```rust
pub struct BudgetPlugin {
    rules: Vec<CompiledBudget>,
    backend: Arc<dyn StateBackend>,
    cel: Arc<CelEvaluator>,
    ledger: Arc<dyn SpendLedger>,         // writes canonical rows to CH
    pricing: Arc<dyn PricingProvider>,    // looks up $/token
    fail_mode: FailMode,
    inheritance: InheritancePolicy,
}

struct CompiledBudget {
    name: String,
    scope_keys_expr: CompiledExpr,        // CEL → list of strings (hierarchy keys + tag keys)
    applies_when_expr: CompiledExpr,
    limit_usd_expr: CompiledExpr,         // CEL → float (dollar amount)
    period: BudgetPeriod,                 // calendar period
    thresholds: Vec<ThresholdRule>,
}

enum BudgetPeriod {
    Monthly,  // resets on calendar month boundary
    Weekly { reset_day: Weekday },
    Daily { reset_hour_utc: u8 },
    Custom { reset_cron: String },
}

struct ThresholdRule {
    at_fraction: f64,                     // e.g., 0.8 for "80% of limit"
    action: BudgetAction,
}

enum BudgetAction {
    SoftWarn,                             // emit metric + alert, allow
    Downgrade { fallback_model: String },
    Block,
    Alert { destinations: Vec<String> },  // pagerduty, slack, etc.
}

#[async_trait]
impl Plugin for BudgetPlugin {
    fn id(&self) -> &str { "budget.hierarchical" }

    fn phases(&self) -> &[Phase] {
        &[
            Phase::PostAuth,            // pre-request check + reservation
            Phase::PostUpstream,        // post-response reconciliation
            Phase::OnError,             // release reservation on failure
        ]
    }

    async fn on_request(&self, ctx: &mut RequestCtx, phase: Phase) -> Decision {
        match phase {
            Phase::PostAuth => self.pre_request_check(ctx).await,
            _ => Decision::Continue,
        }
    }

    async fn on_response(&self, ctx: &mut ResponseCtx, phase: Phase) -> Decision {
        match phase {
            Phase::PostUpstream => self.post_response_reconcile(ctx).await,
            _ => Decision::Continue,
        }
    }

    async fn on_error(&self, ctx: &mut RequestCtx, _err: &PluginError) -> Decision {
        self.release_reservation(ctx).await
    }
}
```

### Pre-request check (detailed)

```rust
impl BudgetPlugin {
    async fn pre_request_check(&self, ctx: &mut RequestCtx) -> Decision {
        // 1. Estimate the cost
        let estimated_cost = self.estimate_cost(ctx).await;

        // 2. Collect all applicable budgets
        let mut applicable: Vec<(&CompiledBudget, Vec<String>)> = vec![];

        for budget in &self.rules {
            // Evaluate applies_when
            let applies = match self.cel.evaluate(&budget.applies_when_expr, &ctx.eval_context()) {
                Ok(CelValue::Bool(b)) => b,
                _ => false,
            };
            if !applies { continue; }

            // Compute scope keys (this budget may apply at multiple levels — hierarchy walk)
            let keys = match self.cel.evaluate(&budget.scope_keys_expr, &ctx.eval_context()) {
                Ok(CelValue::List(items)) => items.into_iter()
                    .filter_map(|v| if let CelValue::String(s) = v { Some(s) } else { None })
                    .collect(),
                Ok(CelValue::String(s)) => vec![s],
                _ => continue,
            };

            applicable.push((budget, keys));
        }

        // 3. Check each applicable budget; collect most-restrictive action
        let mut most_restrictive: Option<BudgetAction> = None;

        for (budget, keys) in &applicable {
            for key in keys {
                let snapshot_key = format!("budget:{}:{}:{}", budget.name, key, self.current_period_id(&budget.period));

                let current = self.backend.get(&snapshot_key).await
                    .ok().flatten()
                    .and_then(|bytes| f64::from_le_bytes(bytes.try_into().ok()?).into())
                    .unwrap_or(0.0);

                let projected = current + estimated_cost;

                // Evaluate the limit
                let mut eval_ctx = ctx.eval_context();
                eval_ctx.state.insert("current".into(), CelValue::Float(current));
                eval_ctx.state.insert("projected".into(), CelValue::Float(projected));

                let limit = match self.cel.evaluate(&budget.limit_usd_expr, &eval_ctx) {
                    Ok(CelValue::Float(n)) => n,
                    Ok(CelValue::Int(n)) => n as f64,
                    _ => continue,
                };

                // Check thresholds (sorted by fraction descending — most restrictive first)
                for threshold in &budget.thresholds {
                    if projected > limit * threshold.at_fraction {
                        most_restrictive = Some(self.combine_actions(
                            most_restrictive.take(),
                            threshold.action.clone(),
                        ));
                    }
                }
            }
        }

        // 4. If any budget would be blocked, reject before reserving
        if matches!(most_restrictive, Some(BudgetAction::Block)) {
            return Decision::Reject {
                status: 429,
                body: "Budget exceeded".into(),
                headers: vec![("X-Budget-Exceeded".into(), "true".into())],
            };
        }

        // 5. Reserve estimated cost on all applicable budgets
        for (budget, keys) in &applicable {
            for key in keys {
                let snapshot_key = format!("budget:{}:{}:{}", budget.name, key, self.current_period_id(&budget.period));
                // TTL = period length + safety margin (e.g., 6 hours past period end)
                let ttl = self.period_ttl(&budget.period);
                if let Err(e) = self.backend.incr_by(&snapshot_key, estimated_cost_as_int(estimated_cost), ttl).await {
                    tracing::error!(error = ?e, "budget reservation failed");
                    match self.fail_mode {
                        FailMode::FailOpen => continue,
                        FailMode::FailClosed => return Decision::Reject {
                            status: 503,
                            body: "budget backend unavailable".into(),
                            headers: vec![],
                        },
                    }
                }
            }
        }

        // 6. Stash the reservation context for post-response reconciliation
        ctx.plugin_state.insert("budget.reserved", PluginValue::F64(estimated_cost));
        ctx.plugin_state.insert("budget.applicable", PluginValue::serialize(&applicable));

        // 7. Apply downgrade if that's the most restrictive action
        match most_restrictive {
            Some(BudgetAction::Downgrade { fallback_model }) => {
                Decision::Modify(RequestModification::SetModel(fallback_model))
            }
            Some(BudgetAction::SoftWarn) => {
                // emit metric, continue
                Decision::Continue
            }
            Some(BudgetAction::Alert { destinations }) => {
                self.emit_alert(ctx, destinations).await;
                Decision::Continue
            }
            None => Decision::Continue,
            Some(BudgetAction::Block) => unreachable!("handled above"),
        }
    }
}
```

### Post-response reconciliation

```rust
impl BudgetPlugin {
    async fn post_response_reconcile(&self, ctx: &mut ResponseCtx) -> Decision {
        let reserved = ctx.plugin_state.get("budget.reserved")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);

        let actual_cost = self.compute_actual_cost(ctx).await;
        let delta = actual_cost - reserved;

        let applicable: Vec<(String, Vec<String>)> = match ctx.plugin_state.get("budget.applicable") {
            Some(v) => v.deserialize().unwrap_or_default(),
            None => return Decision::Continue,
        };

        // 1. Adjust fast-store snapshots by the delta
        for (budget_name, keys) in &applicable {
            for key in keys {
                let snapshot_key = format!("budget:{}:{}:{}", budget_name, key, /* period_id */);
                let delta_int = (delta * 100.0) as i64;  // store cents to avoid float issues
                if let Err(e) = self.backend.incr_by(&snapshot_key, delta_int, /* ttl */).await {
                    tracing::error!(error = ?e, "reconcile delta failed");
                    // Continue — best-effort
                }
            }
        }

        // 2. Write canonical row to spend ledger (ClickHouse)
        let entry = SpendEntry {
            timestamp: ctx.timestamp(),
            inference_id: ctx.inference_id().clone(),
            tenant_id: ctx.identity.tenant_id.clone(),
            org_id: ctx.identity.org_id.clone(),
            team_id: ctx.identity.team_id.clone(),
            user_id: ctx.identity.user_id.clone(),
            tags: ctx.tags.clone(),
            cost_usd: actual_cost,
            input_tokens: ctx.usage.input_tokens,
            output_tokens: ctx.usage.output_tokens,
            model: ctx.routing.model.clone(),
            provider: ctx.routing.provider.clone(),
        };

        if let Err(e) = self.ledger.write(entry).await {
            tracing::error!(error = ?e, "spend ledger write failed");
            // Buffer locally for retry; per resilience plan §7.4.5
        }

        Decision::Continue
    }

    async fn release_reservation(&self, ctx: &mut RequestCtx) -> Decision {
        let reserved = ctx.plugin_state.get("budget.reserved")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);

        if reserved <= 0.0 { return Decision::Continue; }

        let applicable: Vec<(String, Vec<String>)> = ctx.plugin_state.get("budget.applicable")
            .and_then(|v| v.deserialize().ok())
            .unwrap_or_default();

        for (budget_name, keys) in &applicable {
            for key in keys {
                let snapshot_key = format!("budget:{}:{}:{}", budget_name, key, /* period_id */);
                let _ = self.backend.incr_by(&snapshot_key, -((reserved * 100.0) as i64), /* ttl */).await;
            }
        }

        Decision::Continue
    }
}
```

---

## Config schema

```yaml
plugins:
  budget.hierarchical:
    enabled: true
    fail_mode: fail_closed       # budgets default fail-closed; rate limits default fail-open
    inheritance: isolated         # or: share_parent, allocate

    rules:
      # Org-level monthly budget with multi-threshold escalation
      - name: org_monthly
        scope_keys: '[identity.org_id]'
        applies_when: 'true'      # applies to all requests
        period: monthly
        limit_usd: |
          identity.org_id == "consumer_division" ? 100000 :
          identity.org_id == "finance_division"  ? 50000 :
                                                   25000
        thresholds:
          - at_fraction: 0.8
            action: { type: soft_warn }
          - at_fraction: 0.9
            action: { type: downgrade, fallback_model: claude-sonnet-4 }
          - at_fraction: 1.0
            action: { type: block }

      # Team-level monthly budget — must roll up to org
      - name: team_monthly
        scope_keys: '[identity.org_id + ":" + identity.team_id]'
        applies_when: 'has(identity.team_id) && identity.team_id != ""'
        period: monthly
        limit_usd: 10000          # static; could be CEL if team-tier exists
        thresholds:
          - at_fraction: 1.0
            action: { type: block }

      # Per-feature tag-based budget (orthogonal to hierarchy)
      - name: feature_chat_monthly
        scope_keys: '["feature:" + tags.feature]'
        applies_when: 'has(tags.feature) && tags.feature == "customer-chat"'
        period: monthly
        limit_usd: 5000
        thresholds:
          - at_fraction: 1.0
            action:
              type: alert
              destinations: ["#feature-chat-budget-alerts"]

      # Per-user daily budget for SSO-fronted developer tools (Claude Code)
      - name: user_daily_dev
        scope_keys: '[identity.user_id]'
        applies_when: 'identity.sso_provided == true && tags["tz:environment"] == "development"'
        period: daily
        limit_usd: |
          identity.role == "senior_engineer" ? 50.0 :
          identity.role == "engineer"        ? 20.0 :
                                                10.0
        thresholds:
          - at_fraction: 1.0
            action: { type: block }
```

---

## Spend ledger interface

The `SpendLedger` is a separate component. Open question whether it's a Tier 2 plugin or a framework capability — both work.

```rust
#[async_trait]
pub trait SpendLedger: Send + Sync + 'static {
    async fn write(&self, entry: SpendEntry) -> Result<(), LedgerError>;
    async fn query(&self, q: SpendQuery) -> Result<SpendResult, LedgerError>;
}

pub struct SpendEntry {
    pub timestamp: SystemTime,
    pub inference_id: InferenceId,
    pub tenant_id: TenantId,
    pub org_id: OrgId,
    pub team_id: Option<TeamId>,
    pub user_id: Option<UserId>,
    pub app_id: Option<AppId>,
    pub tags: TagMap,
    pub cost_usd: f64,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub model: String,
    pub provider: String,
}

pub struct SpendQuery {
    pub time_range: (SystemTime, SystemTime),
    pub filters: Vec<SpendFilter>,
    pub group_by: Vec<GroupKey>,
    pub limit: Option<u32>,
}

pub enum GroupKey {
    OrgId,
    TeamId,
    UserId,
    Tag(String),
    Model,
    Provider,
    TimeWindow(Duration),
}
```

The ClickHouse implementation writes to the `inferences` table; queries read from materialized views for common dashboard cases and the raw table for ad-hoc analysis.

---

## Pricing provider interface

```rust
#[async_trait]
pub trait PricingProvider: Send + Sync + 'static {
    /// Returns the price per 1M input tokens and per 1M output tokens for
    /// (model, provider) at the given timestamp.
    /// Timestamp matters because pricing is versioned.
    async fn lookup(
        &self,
        model: &str,
        provider: &str,
        at: SystemTime,
    ) -> Result<Pricing, PricingError>;
}

pub struct Pricing {
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    pub effective_from: SystemTime,
    pub effective_to: Option<SystemTime>,
}
```

Default implementation reads from a versioned config file (hot-reloadable per R-C5). Custom implementations can read from external billing systems.

---

## Implementation order (rough)

If starting from a working `StateBackend` and `CelEvaluator`:

1. **`PricingProvider` trait + default file-backed impl.** With versioned timestamps. ~1 day.
2. **`SpendLedger` trait + ClickHouse impl.** Schema, insert path, basic query path. ~3-4 days.
3. **Pre-request check (estimation + threshold evaluation, no reservation yet).** Get the hierarchy walk and CEL evaluation right. ~2-3 days.
4. **Reservation + reconciliation flow.** Two-phase commit semantics. ~3 days.
5. **Error/abort path (release reservation).** ~1 day.
6. **Multi-threshold escalation (soft_warn → downgrade → block).** ~1-2 days.
7. **Per-period reset semantics (monthly, weekly, daily).** Get the time-zone handling right. ~2 days.
8. **Periodic reconciliation job (drift correction).** Compares fast-store against ClickHouse. ~2-3 days.
9. **Integration tests.** End-to-end scenarios: request flows under budget, at threshold, exceeded, multiple budgets, abort recovery. ~3-4 days.
10. **Chaos tests.** Backend failure mid-reservation, pod death mid-request, pricing version changes. ~2 days.

Total: roughly 3 weeks for one engineer to get hierarchical budgets working end-to-end with reconciliation. Longer than rate limits because of the two-phase commit, the ledger integration, and the period semantics.

---

## What this implementation locks in

Same patterns as rate limiting, plus:

- **Two-phase commit pattern** (pre-request reserve, post-response reconcile). Other plugins doing cost-sensitive work follow this.
- **Hierarchy walk pattern.** Other hierarchical plugins (RBAC, access control) follow the same identity-chain traversal.
- **Spend ledger as a queryable component.** FinOps dashboards (story C10), chargeback exports (C8), anomaly detection (C12), trace replay (G10) all read from this surface.
- **Pricing versioning.** Used by anything that calculates cost — billing, reports, downgrade triggers.

---

## Things to watch for during implementation

- **Pre-request estimates must be conservative.** Use `max_tokens` ceiling, not heuristic averages. Customers prefer over-reservation (which adjusts on reconciliation) to under-reservation (which lets requests through that shouldn't).
- **Period boundaries are tricky across time zones.** "Monthly" for which time zone? Default to UTC; allow per-tenant override.
- **Float arithmetic for money is a foot-gun.** Store cents (or microcents) as integers in the fast store; convert at the boundary. ClickHouse can store as `Decimal64(2)` for true money semantics.
- **Reservation TTL should be longer than the longest reasonable request.** 5-10 minutes is typically safe. Streaming agent runs can exceed this; consider explicit reservations for known long-running sessions.
- **Inheritance policy bugs are subtle.** Test exhaustively with hierarchies where some levels have budgets and others don't.
- **Period reset is a write-amplification event.** Many keys expire simultaneously; many new keys are written. Don't do this in a single big transaction.
- **The reconciliation job must be idempotent.** It might run twice on the same data after a failure; the second run must not double-correct.
- **Streaming response cost accumulation.** If you want fine-grained mid-stream enforcement, you need incremental updates per chunk. Default: finalize at stream end.
- **The most-restrictive-action combination logic is order-sensitive.** Make sure "block" beats "downgrade" beats "soft_warn" deterministically.
- **Backend write failure during reservation is a real path.** Pre-request reserves on N keys; if key 4 of N fails, what about keys 1-3 (already incremented)? Either roll back or accept the drift and let reconciliation fix it. Document the choice.

---

## What this does NOT cover

- **Anomaly detection** (story C12) — separate plugin reading from the spend ledger asynchronously; not on the request path.
- **Spend forecasting** (story C11) — separate; same pattern.
- **Tag-based budgets where the budget itself is dynamic** (looked up from external billing system) — extension via `PricingProvider`-like lookup; v2.x.
- **Cross-tenant budget aggregation** — not a v2.0 use case; budgets are per-tenant.
- **Virtual tagging for historical re-attribution** (story M6) — query-time concern, handled by the spend ledger's query path; not the budget plugin's job.
- **Cost forecasting for downgrade decisions** — "if I downgrade, what's the new projected cost?" — not in scope; downgrade is configured per-rule, not dynamically computed.

---

## Prior art — how other systems track LLM spend and enforce budgets

Budgets are less standardized than rate limits — but a handful of reference designs exist worth comparing against.

### LiteLLM — built-in budget tracking

LiteLLM's proxy supports per-key, per-user, per-team, and per-tag budgets with periods (`daily` / `weekly` / `monthly`) and soft/hard thresholds.

- **Storage**: PostgreSQL (via the LiteLLM proxy DB).
- **Enforcement point**: pre-request check against accumulated spend; rejection on hard-limit; soft-limit triggers alerts.
- **Granularity**: keys, users, teams, tags, models — all first-class.
- **Source**: [LiteLLM budgets docs](https://docs.litellm.ai/docs/proxy/users) and surrounding pages; [budget code in BerriAI/litellm](https://github.com/BerriAI/litellm) under `litellm/proxy/`.

**Where we'd differ:** LiteLLM ties budgets directly to the proxy's user/team data model. Our budget plugin would derive scope from `ctx.identity` and `ctx.tags`, with no schema commitment about what "user" or "team" means — a customer can attribute by `tags.cost_center` or `tags.environment` just as easily as by `identity.workspace`.

### AWS Budgets (and the FOCUS spec)

AWS Budgets is the canonical "cloud cost budget" product. It supports cost budgets, usage budgets, RI/savings-plan budgets, with notifications at configurable thresholds and optional automated actions (IAM policy enforcement).

- **Granularity**: any combination of dimensions in AWS billing data (service, account, linked account, region, tag).
- **Enforcement**: notification-only by default; automated actions optional (IAM policy attach, SCP application).
- **Source**: [AWS Budgets overview](https://aws.amazon.com/aws-cost-management/aws-budgets/); aligned with the [FOCUS specification](https://focus.finops.org/) for cloud cost data normalization.

**Where we'd differ:** AWS Budgets is post-hoc (notifications on observed spend); our budget plugin is request-time (enforces before / during the API call). The FOCUS spec gives us the canonical tag taxonomy to align with — `cost_center`, `environment`, `application`, `owner` — so customer FinOps teams can use the same schema across cloud and LLM spend.

### Two-phase commit / saga patterns

The "reserve, commit-or-release" pattern this design uses is a standard distributed-systems building block:

- **Two-phase commit (2PC)**: prepare → commit; classical database transaction protocol.
- **Saga pattern**: forward action with a compensating action on failure; widely used in microservices.

Our two-phase budget commit (reserve in `PostAuth`, commit in `OnResponseEnd`, release in `OnError`) is a saga, not a 2PC — there's no global coordinator and no "prepare" phase that locks. The reservation is optimistic; commit reconciles to actuals.

- **References**: [Gregor Hohpe — Saga pattern overview](https://microservices.io/patterns/data/saga.html); [Pat Helland, "Life Beyond Distributed Transactions" (2007)](https://queue.acm.org/detail.cfm?id=3025012).

### LangChain / LlamaIndex spend tracking

Both frameworks track LLM spend at the application layer (in-process, per-call). Neither enforces budgets; they emit cost metrics for downstream monitoring (Helicone, Langfuse, etc.).

- **Source**: [LangChain `callbacks` system](https://python.langchain.com/docs/concepts/callbacks/); [LlamaIndex token-counting handler](https://docs.llamaindex.ai/en/stable/examples/callbacks/TokenCountingHandler/).

**Where we'd differ:** these are application-side trackers, not gateway-side enforcers. Customers running these alongside our gateway would get spend visibility twice (once at the app, once at the gateway); our plugin's value is enforcement, not visibility.

### Where this design sits in the landscape

| Property | Ours (proposed) | LiteLLM budgets | AWS Budgets | LangChain callbacks |
|---|---|---|---|---|
| Enforcement timing | request-time | request-time | post-hoc | observe-only |
| Granularity | open (CEL over identity + tags) | fixed (key/user/team/tag) | dimensional (service/tag/account) | per-call |
| Two-phase commit | yes (reserve → commit / release) | partial (atomic decrement) | n/a | n/a |
| Hierarchy | yes (org → team → user, rollup) | yes (team rollup) | yes (linked account) | no |
| Pluggable storage | yes (StateBackend trait) | fixed (Postgres) | AWS-internal | none |
| Soft + hard thresholds | yes | yes | yes (notify only) | no |
| Auto-downgrade actions | yes (proposed) | no | no | no |

### What this comparison tells us

- **Request-time enforcement is the load-bearing differentiator.** AWS Budgets is the canonical "budget product" but only notifies — by the time the budget signal fires, the spend has happened. LiteLLM does request-time enforcement; we'd do the same.
- **CEL-driven scope is the differentiator vs. LiteLLM.** Same trade-off as rate limits: simplicity vs. flexibility. CEL lets a customer attribute and budget by arbitrary tag combinations without code changes; LiteLLM requires the dimension to be first-class in the schema.
- **The two-phase commit pattern is standard.** The reserve / commit / release dance is a saga, well-understood, used in microservices for decades. Naming it as such (and not inventing a new term) helps anyone reading the design.
- **Auto-downgrade is the most ambitious piece.** None of the references above implement "near budget? transparently rewrite Opus→Sonnet." This is a feature customers ask for but it's hard to do correctly (which model substitutions are safe? does the substitution change response quality enough to break the customer's app?). The proposal includes it; whether to ship in v2.0 vs v2.x is an open question.

---

## Open questions to resolve before locking the spec

- Is `SpendLedger` a Tier 2 plugin or a framework capability on the request context? Either works; recommend framework capability (it's used by too many plugins to be a regular plugin).
- Same question for `PricingProvider`. Recommend framework capability.
- How is the "most-restrictive action combination" defined when actions are heterogeneous (one budget says "downgrade", another says "alert")? Probably: actions form a lattice with explicit ordering; document it.
- Soft-warn semantics: emit metric? alert via callout? both configurable? Probably configurable, with a sensible default.
- Reservation drift correction: on a schedule, or triggered by detection thresholds? Probably scheduled (every 5 min) plus on-demand for tenant-level reconciliation requests.
- Currency support: USD only in v2.0, or multi-currency? Recommend USD only; multi-currency is v2.x or never.

---

## TL;DR

- `BudgetPlugin` is structurally similar to `RateLimitPlugin` but with three key differences: hierarchical scope walking, two-phase cost commitment (reserve pre-request, reconcile post-response), and integration with the canonical `SpendLedger` (ClickHouse).
- Same `StateBackend` and `CelEvaluator` capabilities; same plugin trait shape.
- Additional dependencies: `SpendLedger` (writes canonical rows to ClickHouse), `PricingProvider` (versioned $/token lookup).
- Implementation: ~3 weeks for one engineer end-to-end.
- The two-phase commit pattern established here propagates to any future plugin doing cost-aware work.
- Defaults: `fail_closed` (budgets are stricter than rate limits), `isolated` inheritance, conservative pre-request estimates, USD only.
