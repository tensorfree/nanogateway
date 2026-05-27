// Shared interface every TypeScript e2e client implements. Mirrors the
// Python `_harness.interface` module in spirit: the Rust harness (e.g.
// `crates/nanogateway/tests/e2e/otel_exact_match.rs` and the SDK matrix
// helper landing alongside the rest of #248) spawns
// `npx tsx _harness/runner.ts <client_module>` for each provider, and
// the runner constructs a `TestConfig` from environment variables
// before driving the named client through its `GatewayClientTest`
// methods.
//
// A new provider = a new `<client_module>.ts` file exposing
// `export class Client implements GatewayClientTest`. No Rust changes
// are required to add one.
//
// `authMode` tells the client which credential lane the gateway is
// running in for this cell so SDKs that need to differ between "send
// a real provider key" and "send a gateway-issued bearer" can branch
// on it:
//
//   - 'builtin'      gateway resolves credentials itself from its env
//                    (`OPENAI_API_KEY`, etc.); `apiKey` is a placeholder
//                    the gateway ignores.
//   - 'dynamic'      operator wired the provider with a `dynamic::`
//                    credential source; `apiKey` is the real provider
//                    secret. Clients forward it in a
//                    `nanogateway-dynamic-api_key` inbound header,
//                    which the gateway substitutes into the configured
//                    upstream credential header (e.g. `Authorization`
//                    for OpenAI, `x-api-key` for Anthropic).
//   - 'gateway-auth' gateway has `auth.required = true`; `apiKey` is a
//                    gateway-issued bearer provisioned via
//                    `POST /v1/api_keys`.

export type AuthMode = "builtin" | "dynamic" | "gateway-auth";

export interface TestConfig {
  readonly baseUrl: string;
  readonly apiKey: string;
  readonly model: string;
  readonly prompt: string;
  readonly authMode: AuthMode;
}

export interface GatewayClientTest {
  setup(cfg: TestConfig): void | Promise<void>;
  sendRequest(prompt: string): Promise<string>;
  sendStreaming(prompt: string): AsyncIterable<string>;
}
