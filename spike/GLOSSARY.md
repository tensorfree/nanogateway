# Glossary - the ubiquitous language

The shared vocabulary of the spike. Terms are grouped by bounded context and point
to where they live in code. `†` means simplified or deferred in the spike.

The rule: concepts do not leak implementation, and leaf values are not naked
primitives. Identifiers and domain names have their own types.

## A. Identity and Auth - who or what is acting

Code: `domain/auth.rs`, `auth/`, `plugins/apikey.rs`, `plugins/idp.rs`, `plugins/authorize.rs`.

| Term | Meaning |
| --- | --- |
| **Identity** | The durable unit that acts: user, service account, or agent. Carries authorship, scope, roles, and memberships. |
| **Execution Context** | The per-call resolved identity facts returned by `AuthService`: identity plus resolved memberships/roles/attributes. |
| **AccountType** | Identity kind: user, service account, or agent. |
| **Authorship** | Static chain: who created or spawned this identity. Rooted at a human in the full design. |
| **DelegationChain** | Dynamic per-call RFC 8693 on-behalf-of chain: one Principal plus ordered Actors. |
| **Principal** | The authority-bearing root of the delegation chain. Authorization reads this authority. |
| **Actor** | A caller acting on behalf of the Principal. Actors may attenuate authority, never expand it. |
| **Scope** | Capability set and workspace set. Actor scope must be a subset of its parent. |
| **AuthService** | Domain service that resolves credentials to identities, owns JIT provisioning, key lifecycle, and directory override. |
| **IdentityStore** | Persistence port behind `AuthService`. The spike uses in-memory; production can use Postgres behind the same trait. |
| **AuthzEngine** | Shared authorization service for data-plane and management-plane targets. |

## B. Tenant and Workspace - structural boundaries

Code: `domain/auth.rs`.

| Term | Meaning |
| --- | --- |
| **Tenant** | The hard customer boundary. Nothing crosses it by accident. |
| **Workspace** | Gateway-owned node for organizing work along the WHAT axis. |
| **WorkspaceKind** | Workspace tree type: project, environment, compliance, criticality, custom. |
| **WorkspaceState** | Operational state of a workspace. The spike keeps the shape small. |
| **Group** † | IdP-flavored WHO grouping. Folded into roles/memberships in the spike. |
| **Data Boundary** † | Jurisdiction/compliance WHERE concept. Deferred. |

## C. Targets and Routing - what the call addresses

Code: `domain/targets.rs`, `domain/provider.rs`, `providers/`, `plugins/resolve.rs`,
`core/runtime/routing.rs`.

| Term | Meaning |
| --- | --- |
| **Provider** | Code-owned upstream kind mounted by config. LLM providers, MCP servers, and future agent runtimes all fit this concept. |
| **Provider instance** | A configured provider name, base URL override, and route projection. |
| **Model** | Model artifact/capability identity. |
| **ModelDeployment** | Concrete provider/model/wire-format address in the full design. |
| **Upstream** | The resolved wire destination: provider, host, SDK-native path, and wire format. |
| **Target** | Uniform governance key: LLM target, MCP tool target, management target in authz. Cross-cutting plugins read this instead of branching on traffic shape. |
| **TargetKey** | Stable string form for audit/rate-limit/metrics, such as `mcp:github:create_issue`. |
| **RouteMount** | A provider or plugin-provided HTTP surface. Route conflicts are config/build errors. |
| **RoutingStrategy** | Plugin contribution that chooses a `RoutePlan` from a scoped `RoutingView`. Used by fallback and fan-out. |
| **RoutePlan** | Engine-consumed routing value: sequential fallback or fan-out. The engine executes; the plugin only proposes. |
| **DispatchPlan** | Ordered fallback candidates for sequential re-dispatch. |
| **FanOutPlan** | Concurrent candidates plus reconciliation strategy. |
| **Reconciliation** | How fan-out becomes one answer: collect-all, first-success, and future quorum/all-settled. |

## D. Transport - how bytes move

Code: `domain/transport.rs`, `core/transport/`.

| Term | Meaning |
| --- | --- |
| **Transport** | Physical byte movement facts: protocol and streaming shape. |
| **Forwarder** | Execution seam for a `Forward`: request plus upstream becomes response. |
| **HttpForwarder** | Live HTTP implementation. |
| **RecordingForwarder** | Test double that records attempted dials and returns scenario responses. |
| **Response** | Status, headers, and `BodyStream`. The gateway preserves wire facts unless a transformer applies. |

## E. Call and Response - canonical request/reply

Code: `domain/request.rs`, `domain/unified.rs`, `wire/`.

| Term | Meaning |
| --- | --- |
| **Request** | Raw inbound HTTP fact: method, path, headers, body. |
| **WireFormatAdapter** | Encoding adapter that can extract model/usage and translate to/from `UnifiedCall` and `UnifiedResponse`. |
| **UnifiedCall** | Canonical translation pivot. It exists when translation or observability needs parsed call structure; passthrough can remain byte-native. |
| **UnifiedResponse** | Canonical response pivot for translated/observed responses. |
| **TranslationVerdict** | Translation result: exact, degraded, or reject before upstream because a hard gap exists. |
| **ResponseTransformer** | Plugin plane that rewrites the answer before delivery. Translation and sanitize use this. |

## F. Cost, Usage, Tags, and Audit

Code: `domain/cost.rs`, `usage/`, `pricing/`, `otel/`, `plugins/usage.rs`,
`plugins/pricing.rs`, `plugins/audit.rs`, `plugins/tags.rs`.

| Term | Meaning |
| --- | --- |
| **Usage** | Domain token usage value. |
| **UsageValue** | Plugin-owned `ContextValue` wrapper for usage on the open extension seam. Kind: `usage.value/v1`. |
| **Cost** | Priced usage value, currently emitted as `pricing.cost`. |
| **Tags** | Client-supplied advisory attribution labels. Unbounded and below the trust line. |
| **Dimensions** | Bounded-cardinality audit/metric fields above the trust line. |
| **AuditRecord** | Replayable record of identity, target, dimensions, and chains. |
| **ContextValue** | Typed extension value with `{ kind, value }` JSON projection for scenarios/audit. |

## G. Work - units of activity

Code: `domain/work.rs`.

| Term | Meaning |
| --- | --- |
| **Task** | User-initiated logical unit of work and future rollup unit. |
| **Session** | One bounded agent execution within a task; can nest. |
| **Lifecycle** | State machines for tasks and sessions. Simplified in the spike. |

## H. Runtime - the frozen framework a plugin plugs into

Code: `core/runtime/`.

| Term | Meaning |
| --- | --- |
| **Stage** | Open integer lifecycle axis. Named constants define the common path, but a new lifecycle position is not a new enum variant. |
| **Middleware** | Atomic decision unit: reads `ActionContext`, returns `Vec<Action>`, declares stage/surface/category/capabilities/reads. |
| **Plugin** | Feature module that registers `PluginParts`. A plugin may contribute middleware, routes, effectors, transformers, selectors, or routing strategies. |
| **PluginParts** | The value returned by a plugin builder: all runtime/control-plane contributions from that plugin. |
| **Capability** | String-named dependency edge. Core capabilities are `core.*`; feature capabilities live with the feature. |
| **Composer** | Builds ordered per-route middleware compositions using capability DAG plus route applicability. |
| **Composition** | The middleware chain selected for a route and refined per call. |
| **ActionContext** | Per-call carrier. Middleware reads it; executor applies `ContextUpdate`s between middleware invocations. |
| **SourceKind** | Closed set of core information sources a middleware may declare it reads. Plugin-specific state uses `Extensions`. |
| **Extensions** | TypeId-keyed open map for plugin-owned `ContextValue`s. |
| **Action** | A value produced by middleware: context update, reactive action, or imperative action. |
| **ContextUpdate** | Populates downstream context. New feature state uses `ContextUpdate::Extension`. |
| **ReactiveAction** | Shapes the current call: reject, resolve, rewrite, forward, fulfill, fetch recording, continue. |
| **ImperativeAction** | External side effect: audit, session persistence/cancel, or plugin-owned custom effect. |
| **Effector** | Execution-plane plugin part that fulfills shortcut terminals, such as cassette replay. |
| **Selector** | Reconciliation plugin part that picks one answer among collected fan-out candidates. |
| **Executor** | Applies actions in live or recording mode. |
| **Services** | Type-keyed dependency-injection bag for shared services. |

## I. Policy and Authorization

Code: `core/runtime/policy.rs`, `auth/authz.rs`, `plugins/authorize.rs`.

| Term | Meaning |
| --- | --- |
| **Policy** | Pure decision rule over context facts. |
| **Verdict** | Allow or deny with reason. |
| **AuthorizationDecision** | Typed decision value recorded for downstream consumers such as audit. |
| **AuthzTarget** | Target shape passed to `AuthzEngine`: LLM, MCP tool, management resource/action. |
| **CEL rule** | Spike policy expression language for authz, timeout, credentials, and similar rules. |

## J. Recorder and Cassettes

Code: `plugins/recorder.rs`, `cassette.rs`, `tests/fixtures/cassettes/`.

| Term | Meaning |
| --- | --- |
| **Cassette** | Recorded request/response fixture, scrubbed for CI review. |
| **CassetteStore** | Record/replay backend. The spike supports memory and filesystem shapes. |
| **Recorder plugin** | Middleware plus effector that records successful responses or fulfills a cassette hit. |
| **Shortcut** | Terminal action served without dialing upstream, such as `FetchRecording`. |

## K. Config and Reload

Code: `config/`, `server.rs`, `gateway.rs`.

| Term | Meaning |
| --- | --- |
| **ConfigManager** | Source of config snapshots. File and watched-file are current forms; DB/GitOps can implement the same trait. |
| **ConfigSnapshot** | Immutable config generation. |
| **Plugin fingerprint** | Plugin-declared string used to decide whether a plugin instance can be reused across hot reload. |
| **MVCC** | In-flight calls hold their generation while a new config can serve new calls. |
| **RouteBundle** | Plugin-owned management route subtree mounted by the server. |

## L. Newtype index

Code: `domain/names.rs` unless noted.

`CallId`, `RoutePath`, `PolicyName`, `Reason`, `TenantName`, `Hostname`,
`ToolName`, `PluginName`, `MiddlewareName`, `DimensionKey`, `DimensionValue`,
`AnnotationKey`, `TagKey`, `TagValue`, `WorkspaceKindName`, `StatusCode`,
`MaxTokens`, plus entity ids in their bounded contexts:
`IdentityId`, `TenantId`, `WorkspaceId`, `ModelId`, `ProviderId`,
`WireFormatId`, `DeploymentId`, `UpstreamId`, `TaskId`, `SessionId`.
