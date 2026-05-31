//! Integration tests — the architectural demonstrations, as real tests.
//!
//! These used to live in `main.rs` as print-only demos. They belong here:
//! `cargo test` runs them with assertions, and `main.rs` stays a stable,
//! tiny gateway entrypoint. Moving them here is itself the additivity proof —
//! demos are not features, and features don't touch `main.rs`.
//!
//! Each test builds its own `Composer` from `config.yaml` (cwd = crate root
//! when `cargo test` runs), so they're independent.

use std::sync::Arc;

use spike::config::file::{FileConfigManager, WatchedFileConfigManager};
use spike::config::manager::{ConfigManager, ConfigSnapshot};
use spike::domain::names::{RoutePath, StatusCode};
use spike::layers::cross_session::SessionRegistry;
use spike::layers::LayerDeps;
use spike::core::runtime::composer::Composer;
use spike::core::runtime::executor::{Executor, LiveExecutor};
use spike::core::runtime::pipeline::Pipeline;
use spike::core::runtime::services::{Persistent, Services};
use spike::scenarios::scenario::Scenario;
use spike::vcr::store::{FixtureStore, FixtureStoreHandle, MemoryFixtureStore};

/// Build a `Services` registry with the shared infra a test needs — the same
/// two services the real composition root provides (FINDING F19).
fn test_services(registry: SessionRegistry) -> Services {
    let store: Arc<dyn FixtureStore> = Arc::new(MemoryFixtureStore::default());
    let mut services = Services::new();
    services.insert(Arc::new(registry));
    services.insert(Arc::new(FixtureStoreHandle(store)));
    services
}

/// Parse the baseline `config.toml` snapshot.
async fn baseline_snapshot() -> ConfigSnapshot {
    let provider = FileConfigManager::new("config-governance.toml");
    let mut rx = provider.subscribe();
    rx.recv().await.expect("config event")
}

/// Load `config.toml` and build a Composer + deps with a fresh registry.
async fn boot() -> (ConfigSnapshot, Composer, LayerDeps, SessionRegistry) {
    let snapshot = baseline_snapshot().await;
    let registry = SessionRegistry::default();
    let deps = LayerDeps {
        services: test_services(registry.clone()),
        persistent: Persistent::new(),
        plugins: snapshot.plugins.clone(),
    };
    let composer = Composer::build(&snapshot, &deps).expect("composer builds");
    (snapshot, composer, deps, registry)
}

// ── E2: production vs execution — LiveExecutor applies Imperatives ──────────

#[tokio::test]
async fn live_executor_applies_cancel_session() {
    use spike::domain::work::{SessionId, SessionLifecycle};

    // Fresh registry seeded with the target the scenario cancels.
    let registry = SessionRegistry::default();
    let target = SessionId("session-7c2a".to_string());
    registry.record(target.clone(), SessionLifecycle::Active).await;

    let content = std::fs::read_to_string("scenarios/04-cross-session-cancel.yaml").unwrap();
    let scenario: Scenario = serde_yaml::from_str(&content).unwrap();

    // The scenario brings a gateway DELTA (baseline + cross-session). Merge it
    // onto the baseline and build the composer from THAT, with deps carrying the
    // seeded registry, so the cross-session Layer and the executor share one.
    let delta = scenario.gateway.as_ref().expect("scenario 04 declares a gateway delta");
    let merged = baseline_snapshot().await.with_delta(delta);
    let deps = LayerDeps {
        services: test_services(registry.clone()),
        persistent: Persistent::new(),
        plugins: merged.plugins.clone(),
    };
    let composer = Composer::build(&merged, &deps).unwrap();

    let mut ctx = scenario.build_context();
    let executor = LiveExecutor::new(registry.clone());
    let outcome = Pipeline::new(composer).run(&mut ctx, &executor).await.unwrap();
    assert_eq!(outcome.status, StatusCode(200));

    // The postcondition that RecordingExecutor would NOT satisfy:
    assert_eq!(
        registry.lifecycle(&target).await,
        Some(SessionLifecycle::Cancelled),
        "LiveExecutor must apply Imperative::CancelSession"
    );
}

// ── S3: multi-Actor delegation chain propagates to audit ───────────────────

#[tokio::test]
async fn multi_actor_chain_authorizes_on_principal() {
    let (_snap, composer, _deps, _) = boot().await;
    let content = std::fs::read_to_string("scenarios/07-multi-actor-delegation.yaml").unwrap();
    let scenario: Scenario = serde_yaml::from_str(&content).unwrap();
    let ctx = scenario.build_context();

    // The chain is constructed with monotonic attenuation (build_context would
    // have panicked otherwise). Authority anchors on the Principal.
    let chain = ctx.delegation_chain.as_ref().expect("chain present");
    assert_eq!(chain.principal.identity.0, "alice@bigcorp");
    assert_eq!(chain.actors.len(), 2);
    assert_eq!(ctx.authorizing_identity().unwrap().0, "alice@bigcorp");

    let mut ctx = ctx;
    let executor = LiveExecutor::new(SessionRegistry::default());
    let outcome = Pipeline::new(composer).run(&mut ctx, &executor).await.unwrap();
    assert_eq!(outcome.status, StatusCode(200), "Principal alice is authorized");
}

// ── S1: cross-format dispatch — OpenAI in, Anthropic on the wire, OpenAI out ─

#[test]
fn cross_format_openai_anthropic_openai() {
    use spike::domain::targets::WireFormatId;
    use spike::domain::unified::{Delta, UnifiedResponse};

    let registry = spike::wire::default_registry();

    // Customer sends OpenAI shape.
    let payload = br#"{"model":"gpt-5","messages":[{"role":"user","content":"hi"}]}"#;
    let openai = registry.get(&WireFormatId("openai-chat-completions".into())).unwrap();
    let unified = openai.parse_request(payload).unwrap();
    assert_eq!(unified.model.as_ref().unwrap().0, "gpt-5");

    // Same UnifiedCall serialized to Anthropic wire for the upstream.
    let anthropic = registry.get(&WireFormatId("anthropic-messages".into())).unwrap();
    let to_upstream = anthropic.serialize_request(&unified).unwrap();
    assert!(std::str::from_utf8(&to_upstream).unwrap().contains("\"model\":\"gpt-5\""));

    // Anthropic stream response → serialized back to the customer in OpenAI SSE.
    let resp = UnifiedResponse::Stream(vec![Delta { content: "ok".into() }]);
    let to_customer = openai.serialize_response(&resp).unwrap();
    let s = std::str::from_utf8(&to_customer).unwrap();
    assert!(s.contains("data: "));
    assert!(s.contains("[DONE]"));
}

// ── S4: budget exhaustion fans out N CancelSession Imperatives ─────────────

#[tokio::test]
async fn budget_exhaustion_cancels_all_sessions() {
    use spike::domain::auth::{
        AccountType, Authorship, Identity, IdentityId, Scope, Tenant, TenantId, Workspace,
        WorkspaceId, WorkspaceKind, WorkspaceState,
    };
    use spike::domain::names::{CallId, RoutePath, TagKey, TagValue, TenantName};
    use spike::domain::targets::{DeploymentId, Target};
    use spike::domain::unified::{CallKind, Message, UnifiedCall};
    use spike::domain::work::{SessionId, SessionLifecycle};
    use spike::layers::budget::{BudgetConfig, BudgetLayer};
    use spike::core::runtime::context::ActionContext;
    use spike::core::runtime::layer::Layer;
    use spike::core::runtime::middleware::Middleware;
    use std::collections::{BTreeSet, HashMap};

    let registry = SessionRegistry::default();
    let victims: Vec<SessionId> = (0..5).map(|i| SessionId(format!("acme-{i:02}"))).collect();
    for id in &victims {
        registry.record(id.clone(), SessionLifecycle::Active).await;
    }

    let mut ctx = ActionContext::new(CallId::new("trigger"), RoutePath::new("/v1/llm"));
    ctx.identity = Some(Identity {
        id: IdentityId("alice@acme".into()),
        account_type: AccountType::User,
        tenant: TenantId("acme".into()),
        authorship: Authorship::human_root(),
        memberships: vec![WorkspaceId("acme-prod".into())],
        max_scope: Scope { permissions: BTreeSet::from(["*".to_string()]), workspaces: BTreeSet::new() },
        roles: BTreeSet::new(),
    });
    ctx.tenant = Some(Tenant { id: TenantId("acme".into()), name: TenantName::new("Acme") });
    ctx.workspace = Some(Workspace {
        id: WorkspaceId("acme-prod".into()),
        tenant: TenantId("acme".into()),
        kind: WorkspaceKind::Project,
        state: WorkspaceState::Active,
    });
    ctx.target = Some(Target::Llm { deployment: DeploymentId("claude-opus-4-7@anthropic".into()) });
    ctx.unified_call = Some(UnifiedCall {
        kind: CallKind::LlmInference, model: None,
        messages: vec![Message { role: "user".into(), content: "ping".into() }],
        tool: None, max_tokens: None,
    });
    ctx.tags.insert(TagKey::new("cumulative-cost-usd"), TagValue::new("2.50"));

    let mut tenants = HashMap::new();
    tenants.insert(TenantId("acme".into()), 1.00);
    let layer = BudgetLayer::new(BudgetConfig { tenants }, registry.clone());
    let mw: Arc<dyn Middleware> = Layer::middlewares(&layer).into_iter().next().unwrap();
    let actions = mw.run(&ctx).await.unwrap();

    // N cancels + 1 short-circuit.
    assert_eq!(actions.len(), victims.len() + 1);

    let executor = LiveExecutor::new(registry.clone());
    for a in &actions {
        let _ = executor.apply(&mut ctx, a).await;
    }
    for id in &victims {
        assert_eq!(registry.lifecycle(id).await, Some(SessionLifecycle::Cancelled));
    }
}

// ── Hot-reload: config change → new Arc<Composition> (MVCC) ────────────────

#[tokio::test]
async fn hot_reload_swaps_composition_arc() {
    use std::time::Duration;

    let (_snap, _c, deps, _) = boot().await;

    let tmp = std::env::temp_dir().join(format!("spike-hot-test-{}.toml", std::process::id()));
    // Reference a KNOWN provider by name (F13/F17: config names, doesn't define
    // or place). Its route is projected as /v1/proxy/anthropic/v1/messages.
    let providers = "[providers.anthropic]\n";
    let route = RoutePath::new("/v1/proxy/anthropic/v1/messages");
    let v1 = format!(
        "enable = [\"auth-resolve\", \"scope-resolve\", \"authorize\", \"rate-limit\", \"routing\", \"translation\", \"dispatch-llm\", \"audit\"]\n{providers}"
    );
    tokio::fs::write(&tmp, &v1).await.unwrap();

    let provider = WatchedFileConfigManager::new(&tmp, Duration::from_millis(40));
    let mut rx = provider.subscribe();
    let snap1 = rx.recv().await.unwrap();
    let comp1 = Composer::build(&snap1, &deps).unwrap()
        .base_composition(&route).unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;
    let v2 = format!(
        "enable = [\"auth-resolve\", \"scope-resolve\", \"authorize\", \"rate-limit\", \"routing\", \"translation\", \"dispatch-llm\", \"audit\", \"extract-usage\", \"pricing\"]\n{providers}"
    );
    tokio::fs::write(&tmp, &v2).await.unwrap();

    let snap2 = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    let comp2 = Composer::build(&snap2, &deps).unwrap()
        .base_composition(&route).unwrap();

    let n1: usize = comp1.by_stage.values().map(|v| v.len()).sum();
    let n2: usize = comp2.by_stage.values().map(|v| v.len()).sum();
    assert!(n2 > n1, "v2 added Middlewares (extract-usage + pricing)");
    assert!(!Arc::ptr_eq(&comp1, &comp2), "MVCC: new config → new Arc, not mutation");

    let _ = tokio::fs::remove_file(&tmp).await;
}

// ── F20: two non-core plugins share a typed value via Extensions ────────────

#[tokio::test]
async fn extension_shared_across_plugins_and_validated() {
    use spike::config::manager::ConfigSnapshot;
    use spike::domain::names::{CallId, LayerName, TagKey, TagValue};
    use spike::core::runtime::context::ActionContext;
    use spike::core::runtime::executor::RecordingExecutor;
    use spike::providers::ProviderMounts;

    let deps = LayerDeps {
        services: test_services(SessionRegistry::default()),
        persistent: Persistent::new(),
        plugins: Default::default(),
    };
    let route = RoutePath::new("/v1/proxy/anthropic/v1/messages");

    // (1) risk-score (producer) puts a non-canonical `RiskScore` in the typed
    // Extensions map; risk-gate (consumer) reads it BY TYPE and denies. Neither
    // value nor handoff touches any core type.
    let snap = ConfigSnapshot {
        enable: vec![LayerName::new("risk-score"), LayerName::new("risk-gate")],
        providers: ProviderMounts::defaults(["anthropic"]),
        ..Default::default()
    };
    let composer = Composer::build(&snap, &deps).expect("both plugins → valid config");
    let mut ctx = ActionContext::new(CallId::new("risk-call"), route.clone());
    ctx.tags.insert(TagKey::new("risk-signal"), TagValue::new("high"));
    let outcome = Pipeline::new(composer)
        .run(&mut ctx, &RecordingExecutor::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, StatusCode(403), "risk-gate denied on the producer's RiskScore");

    // (2) Config validation: enable the consumer WITHOUT the producer → the
    // boot-time capability check rejects it, naming the missing capability.
    let broken = ConfigSnapshot {
        enable: vec![LayerName::new("risk-gate")],
        providers: ProviderMounts::defaults(["anthropic"]),
        ..Default::default()
    };
    let err = match Composer::build(&broken, &deps) {
        Ok(_) => panic!("config validation must reject risk-gate without risk-score"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("risk-scored"),
        "config validation must name the unproduced capability, got: {err}"
    );
}

// ── Priority override reorders independent layers, but the DAG dominates ────

#[tokio::test]
async fn priority_override_respects_capability_dag() {
    use spike::config::manager::ConfigSnapshot;
    use spike::domain::names::LayerName;
    use spike::core::runtime::stage::{Priority, Stage};

    let (snap, _c, deps, _) = boot().await;
    let route = RoutePath::new("/v1/proxy/anthropic/v1/messages");

    let names_at = |snapshot: &ConfigSnapshot, stage: Stage| -> Vec<String> {
        Composer::build(snapshot, &deps)
            .unwrap()
            .base_composition(&route)
            .unwrap()
            .middlewares_at(stage)
            .iter()
            .map(|m| m.name().to_string())
            .collect()
    };
    let idx = |v: &[String], n: &str| v.iter().position(|x| x == n);

    // (1) Independent same-stage layers reorder under a priority override.
    // authorize + rate-limit both sit at PreDispatchPolicy with no capability
    // edge between them, so priority decides their order.
    let default_order = names_at(&snap, Stage::PreDispatchPolicy);
    assert!(idx(&default_order, "authorize").is_some());
    assert!(idx(&default_order, "rate-limit").is_some());

    let mut bumped = snap.clone();
    bumped.priority.insert(LayerName::new("rate-limit"), Priority(350));
    let new_order = names_at(&bumped, Stage::PreDispatchPolicy);
    assert!(
        idx(&new_order, "rate-limit") < idx(&new_order, "authorize"),
        "priority override must move rate-limit before authorize (independent peers)"
    );

    // (2) The DAG is the HARD constraint. Even forcing pricing to the lowest
    // possible priority, it stays after extract-usage (pricing requires the
    // USAGE_EXTRACTED capability extract-usage provides). Priority never wins
    // over a dependency.
    let mut pricing_first = snap.clone();
    pricing_first.priority.insert(LayerName::new("pricing"), Priority(0));
    let rs = names_at(&pricing_first, Stage::ResponseStream);
    if idx(&rs, "pricing").is_some() && idx(&rs, "extract-usage").is_some() {
        assert!(
            idx(&rs, "extract-usage") < idx(&rs, "pricing"),
            "capability DAG must dominate a priority override (consumer never precedes provider)"
        );
    }
}

// ── Wire round-trip: parse → serialize → reparse equality ──────────────────

#[test]
fn wire_format_roundtrips_both_directions() {
    use spike::domain::targets::WireFormatId;
    use spike::domain::unified::{Delta, UnifiedResponse};

    let registry = spike::wire::default_registry();
    let adapter = registry.get(&WireFormatId("anthropic-messages".into())).unwrap();

    let raw = br#"{"model":"claude-opus-4-7","messages":[{"role":"user","content":"hi"}],"max_tokens":1024}"#;
    let parsed = adapter.parse_request(raw).unwrap();
    let reparsed = adapter.parse_request(&adapter.serialize_request(&parsed).unwrap()).unwrap();
    assert_eq!(parsed.model, reparsed.model);
    assert_eq!(parsed.messages.len(), reparsed.messages.len());

    let stream = UnifiedResponse::Stream(vec![
        Delta { content: "Hello ".into() },
        Delta { content: "world".into() },
    ]);
    let sse = adapter.serialize_response(&stream).unwrap();
    match adapter.parse_response(&sse).unwrap() {
        UnifiedResponse::Stream(deltas) => {
            assert_eq!(deltas.len(), 2);
            assert_eq!(deltas[0].content, "Hello ");
        }
        _ => panic!("expected Stream"),
    }
}

// ── The governance scenario suite — moved out of main.rs (main now boots the
//    real gateway server; scenario validation lives in `cargo test`). ─────────
#[tokio::test]
async fn governance_scenarios_all_pass() {
    use spike::scenarios::runner::ScenarioRunner;
    let (snapshot, composer, deps, _) = boot().await;
    let runner = ScenarioRunner::new(snapshot, composer, deps);
    let results = runner.run_directory("scenarios").await.expect("run scenarios");
    let failed: Vec<_> = results.iter().filter(|r| !r.passed).collect();
    assert!(
        failed.is_empty(),
        "governance scenarios failed: {:?}",
        failed.iter().map(|r| (r.name.clone(), r.diffs.clone())).collect::<Vec<_>>()
    );
    assert!(results.len() >= 5, "expected the governance suite to run");
}
