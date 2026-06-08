//! # Chapter 13 — Tool/MCP governance: the SAME engine governs non-LLM traffic
//!
//! The central, long-unproven claim of the architecture (`tool-governance.md`): *"if an LLM
//! rate-limit / ACL / audit Middleware can't be used on an MCP tool call without modification,
//! transport and domain are still conflated."* This chapter falsifies that risk.
//!
//! A tool call enters as MCP JSON-RPC (`tools/call`). The `mcp` plugin (INGRESS) resolves it into
//! a first-class **`Target::McpTool`** + a canonical `UnifiedCall` carrying the `ToolInvocation`.
//! From there EVERYTHING is the generic machinery already built for LLM calls:
//!   * **`authorize`** builds an `AuthzTarget::McpTool` and runs the *same* CEL through the *same*
//!     `AuthzEngine` — and because the tool's `arguments` are in the target, a rule gates not just
//!     *which tool* but *with what arguments* (the moat: argument-level governance).
//!   * the generic **`Target::key()`** is `mcp:github:create_issue` — a cross-cutting middleware
//!     (rate-limit / audit) reads it WITHOUT branching on the traffic shape.
//!   * dispatch rides the *same* `Forward` terminal + `Forwarder` seam — an MCP client is just
//!     another transport; the mock upstream returns the tool result.
//!
//! The proof that this is additive, not a core change, is `tests/core_is_frozen.rs`: `src/core/`
//! is untouched. Mock JSON-RPC — protocol fidelity is not the point.

use spike::scenarios::{decide, execute, Drive, Upstream};

/// **An allowed tool call flows through the whole governed pipeline and is served.** Alice is
/// permitted `list_issues`; the call resolves to `Target::McpTool`, authorizes, dials the MCP
/// server (mock), and the client receives the tool result — the *same* path an LLM call takes.
#[tokio::test]
async fn an_allowed_tool_call_is_governed_and_served() {
    let config = r#"
[providers.github]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.mcp]

[[authz.rules]]
server = "github"
tool   = "list_issues"
cel    = 'identity.id == "alice"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  headers: { tensorzero-api-key: sk-alice }
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{"repo":"acme/widgets"}}}'
upstream:
  status: 200
  body: '{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"issue 42 flaky test"}]}}'
expect:
  forward: { host: mcp.github.local, path: /mcp }
  body: 'issue 42 flaky test'
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
    // Over a real socket too — a governed tool call survives the HTTP server boundary exactly like
    // an LLM call (the JSON-RPC body is carried, authorized, dialed, and the result relayed back).
    execute(Drive::OverHttp, Upstream::Mock, config, scenario).await;
}

/// **Over the REAL transport — a tool call dialed by the actual `HttpForwarder`.** Same as the
/// allowed case, but `Upstream::LocalHttp` re-hosts the MCP server to a real localhost mock that
/// RECORDS what it received. Proves the JSON-RPC body is forwarded byte-faithfully over the wire
/// and the tool result relayed back — MCP needs no MCP-specific mock server; it rides the same
/// byte-blind forwarder/mock the LLM path uses (the "httprecorder equivalent").
#[tokio::test]
async fn an_allowed_tool_call_over_the_real_transport() {
    let config = r#"
[providers.github]

[plugins.apikey]

[plugins.mcp]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_issues","arguments":{"repo":"acme/widgets"}}}'
upstream:
  status: 200
  body: '{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"issue 42 flaky test"}]}}'
expect:
  forward:
    host: mcp.github.local                       # not asserted under LocalHttp (it's the local mock)
    path: /mcp
    received_body: '"name":"list_issues"'        # the JSON-RPC body reached the upstream over the wire
  body: 'issue 42 flaky test'
"#;
    execute(Drive::InProcess, Upstream::LocalHttp, config, scenario).await;
}

/// **Argument-level governance — the moat.** The rule allows `create_issue` ONLY against the
/// `acme/sandbox` repo (`target.args.repo`). A call to `acme/production` is rejected **403** by
/// the *same* engine and CEL that gates LLM calls — the tool's *arguments* are first-class policy
/// input, not opaque bytes. This is the capability an LLM-only gateway cannot express.
#[tokio::test]
async fn a_tool_call_is_denied_by_an_argument_level_rule() {
    let config = r#"
[providers.github]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.mcp]

[[authz.rules]]
server = "github"
tool   = "create_issue"
cel    = 'target.args.repo == "acme/sandbox"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  headers: { tensorzero-api-key: sk-alice }
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"create_issue","arguments":{"repo":"acme/production","title":"oops"}}}'
expect:
  reject: 403
"#;
    decide(config, scenario).await;
}

/// **The same rule allows the permitted arguments.** `create_issue` against `acme/sandbox`
/// satisfies the argument-level CEL → authorized, dialed, served. Same engine, same rule, opposite
/// arguments → opposite verdict. Proves the deny above is the rule biting, not the tool being
/// blanket-blocked.
#[tokio::test]
async fn the_same_rule_allows_the_permitted_arguments() {
    let config = r#"
[providers.github]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.mcp]

[[authz.rules]]
server = "github"
tool   = "create_issue"
cel    = 'target.args.repo == "acme/sandbox"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  headers: { tensorzero-api-key: sk-alice }
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"create_issue","arguments":{"repo":"acme/sandbox","title":"ok"}}}'
upstream:
  status: 200
  body: '{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"created issue 99"}]}}'
expect:
  forward: { host: mcp.github.local, path: /mcp }
  body: 'created issue 99'
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **An anonymous caller is rejected 401 at a ruled tool.** The keystone holds for tool traffic
/// exactly as for LLM traffic: a rule applies but there is no identity → 401 (not 403). Same
/// `evaluate` path, same precedence (authenticate-then-authorize).
#[tokio::test]
async fn an_anonymous_tool_call_is_rejected_401() {
    let config = r#"
[providers.github]

[users.alice]
tenant   = "acme"
credentials  = { api-key = ["sk-alice"] }

[plugins.apikey]

[plugins.mcp]

[[authz.rules]]
server = "github"
tool   = "create_issue"
cel    = 'target.args.repo == "acme/sandbox"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"create_issue","arguments":{"repo":"acme/sandbox","title":"x"}}}'
expect:
  reject: 401
"#;
    decide(config, scenario).await;
}

/// **An unruled tool is public.** No rule scopes `search_code`, so it is allowed by default — the
/// data-plane default-ALLOW, identical to an unruled LLM model. Governance is opt-in per tool, not
/// a blanket gate.
#[tokio::test]
async fn an_unruled_tool_is_public() {
    let config = r#"
[providers.github]

[plugins.apikey]

[plugins.mcp]

[[authz.rules]]
server = "github"
tool   = "create_issue"
cel    = 'target.args.repo == "acme/sandbox"'
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"name":"search_code","arguments":{"q":"TODO"}}}'
upstream:
  status: 200
  body: '{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"3 matches"}]}}'
expect:
  forward: { host: mcp.github.local, path: /mcp }
  body: '3 matches'
"#;
    execute(Drive::InProcess, Upstream::Mock, config, scenario).await;
}

/// **A malformed tool call is a client error, never dispatched.** A body missing `params.name`
/// can't be shaped into a `Target` → the `mcp` plugin rejects **400** before any effect. The
/// gateway never dials on a malformed invocation.
#[tokio::test]
async fn a_malformed_tool_call_is_rejected_400() {
    let config = r#"
[providers.github]

[plugins.mcp]
"#;
    let scenario = r#"
request:
  method: POST
  path: /v1/proxy/github/mcp
  body: '{"jsonrpc":"2.0","method":"tools/call","params":{"arguments":{"q":"x"}}}'
expect:
  reject: 400
"#;
    decide(config, scenario).await;
}

/// **The generic cross-cutting key.** `Target::key()` renders `mcp:{server}:{tool}` for a tool
/// call and `llm:{deployment}` for an LLM call — one variant-agnostic string. A rate-limit / audit
/// middleware dimensions on `ctx.target.key()` with NO branch on the traffic shape, which is the
/// whole point of `tool-governance.md`. (Pure check of the key the dispatch path computes.)
#[test]
fn the_target_key_is_uniform_across_traffic_shapes() {
    use spike::domain::names::ToolName;
    use spike::domain::targets::{DeploymentId, Target, UpstreamId};

    let tool = Target::McpTool {
        upstream: UpstreamId("github".into()),
        tool: ToolName::new("create_issue"),
    };
    assert_eq!(tool.key().as_str(), "mcp:github:create_issue");

    let llm = Target::Llm { deployment: DeploymentId("gpt-5".into()) };
    assert_eq!(llm.key().as_str(), "llm:gpt-5");
}
