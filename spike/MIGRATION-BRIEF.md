# Why replace the old root code

The old gateway has useful implementation assets: provider knowledge, config validation,
auth/admin behavior, OTEL parsers, rate-limit behavior, upstream error handling, and e2e
coverage. Those should be migrated. The part to replace is the architectural center of
gravity.

The root design is organized around the HTTP proxy path plus feature-specific supporting
modules. That works while features are local to one handler flow. It becomes expensive when
a feature must cross planes: auth plus management API, fallback plus credentials plus
translation, usage plus pricing plus fan-out, MCP/tool governance plus audit, or managed
agents where observation and control do not happen at the same place.

The spike makes the gateway a product platform instead of a proxy with branches.

## The product reason

Enterprise gateway work is not "add one more model." It is repeated cross-cutting control:

- who may call what
- which credentials are used
- whether the call should route, fan out, fall back, or stop
- how usage, price, tags, audit, and traces are attributed
- whether the same policy applies to LLM calls, tools, management APIs, and managed agents
- whether customers can validate their config before deployment

If every moderately complex feature touches the HTTP handler, config structs, tests, and
provider logic at once, development slows down and regressions become normal. The spike's
claim is that these concerns should land as additive units behind stable seams.

## The architectural difference

| Concern | Old root tendency | Spike architecture |
| --- | --- | --- |
| Feature entrypoint | HTTP handler path grows new branches | plugin contributes `PluginParts` |
| Decision vs execution | often coupled in request handling | `evaluate` decides; `serve` executes |
| Config source | file-shaped config is central | `ConfigManager` emits snapshots; source is replaceable |
| Stateful backends | feature-specific wiring | typed `Services` ports |
| Provider knowledge | config and handler know provider details | provider and wire adapters own vendor facts |
| Cross-cutting policy | implemented per flow | middleware over uniform `ActionContext` / `Target` |
| Replay/testing | external/e2e-heavy | scenario harness drives the real gateway path |
| Fallback/fan-out | easy to become side-calls | dispatch kernel re-runs the full governed pipeline |
| Extension state | new fields/enums per feature | feature-owned `ContextValue` on `Extensions` |
| Safety boundary | convention | frozen-core guards and namespace checks |

## Migration strategy

Do not port by copying the old handler. Port by moving assets into the new ownership model:

| Old asset | New home |
| --- | --- |
| provider route facts | `providers/*` |
| provider request/response parsers | `wire/*` adapters |
| upstream HTTP behavior | `Forwarder` implementation |
| auth store and API key lifecycle | `AuthService` / `IdentityStore` / `apikey` routes |
| admin authorization | `AuthzEngine` with `Management { resource, action }` targets |
| OTEL parser/export knowledge | `otel` service + `unified` / wire adapters |
| rate-limit behavior | `ratelimit` service + middleware |
| retries/fallback/upstream errors | routing strategy + dispatch kernel |
| config validation | `ConfigSnapshot` build-time checks |
| e2e fixtures | chapter scenarios and cassettes |

The migration is therefore mostly extraction and re-homing, not invention. The old code's
provider-specific and backend-specific knowledge remains valuable; the spike gives it a
place to live where the next feature does not reopen the same files again.

## Why now

The expensive rewrite risk is not "can we reimplement passthrough." The risk is discovering
too late that fallback, fan-out, MCP governance, audit, usage, pricing, and managed-agent
control all need different internal shapes.

The spike has already forced those shapes into the open:

- frozen core plus open `Stage`, `Capability`, `Extensions`, and `Services`
- dispatch kernel for single, fallback, and fan-out attempts
- response-transform plane for translation and sanitize
- post-effect plane for usage, pricing, audit, recorder, OTEL
- shared authz vocabulary for data and management planes
- scenario harness that tests behavior without handler-specific plumbing

That is the reason to replace the old center. Keep the old product knowledge; move it into
an engine designed for extension.
