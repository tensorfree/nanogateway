// Shared interface every TypeScript e2e client implements. Mirrors the
// Python `_harness.interface` module in spirit: the Rust harness in
// `crates/nanogateway/tests/e2e/otel_exact_match.rs` spawns
// `npx tsx _harness/runner.ts <client_module>` for each provider, and
// the runner constructs a `TestConfig` from environment variables before
// driving the named client through its `GatewayClientTest` methods.
//
// A new provider = a new `<client_module>.ts` file exposing
// `export class Client implements GatewayClientTest`. No Rust changes
// are required to add one.

export interface TestConfig {
  readonly baseUrl: string;
  readonly apiKey: string;
  readonly model: string;
  readonly prompt: string;
}

export interface GatewayClientTest {
  setup(cfg: TestConfig): void | Promise<void>;
  sendRequest(prompt: string): Promise<string>;
}
