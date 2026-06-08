// OpenAI Chat Completions client for the e2e harness, driven through
// OpenAI's official Node SDK.
//
// Driven by `npx tsx _harness/runner.ts openai_chat_simple` from the SDK
// matrix helper. The runner passes the gateway base URL via
// `NANOGATEWAY_BASE_URL`; the gateway's `openai` provider routes
// `/v1/proxy/openai/v1/chat/completions` to
// `api.openai.com/v1/chat/completions` with the resolved bearer token.
//
// The SDK natively sends `apiKey` as `Authorization: Bearer`. Auth-mode
// behavior mirrors the Python `openai_chat_simple.py`:
//
//   - 'builtin'      the gateway resolves the bearer from its own
//                    `OPENAI_API_KEY` env; the SDK's outbound key is a
//                    placeholder it ignores.
//   - 'gateway-auth' the gateway's auth middleware checks
//                    `Authorization: Bearer <workspace-key>`, which is
//                    exactly the bearer the SDK sends.
//   - 'dynamic'      the gateway resolves the upstream bearer from the
//                    inbound `nanogateway-dynamic-openai_api_key` header.
//                    The client self-supplies the real OpenAI key via that
//                    header and intentionally passes a fake `apiKey` to the
//                    SDK so the outbound `Authorization: Bearer` is a
//                    known-bad value — if the gateway's dynamic override
//                    regresses and the SDK's header reaches upstream, the
//                    upstream returns 401 and the test fails loudly rather
//                    than passing via a silent env-fallback.

import OpenAI from "openai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "gpt-4o-mini";
  static readonly DEFAULT_PROMPT = "Hello from the exact-match test.";

  private cfg!: TestConfig;
  private client!: OpenAI;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    let apiKey: string;
    let defaultHeaders: Record<string, string> | undefined;
    if (cfg.authMode === "dynamic") {
      // Send the real key only via the dynamic header; pass a fake
      // `apiKey` to the SDK so the outbound `Authorization: Bearer` is a
      // known-bad value the gateway's dynamic resolution must replace.
      // See the module docstring for why.
      defaultHeaders = { "nanogateway-dynamic-openai_api_key": cfg.apiKey };
      apiKey = "fake-not-a-real-openai-key";
    } else {
      defaultHeaders = undefined;
      apiKey = cfg.apiKey;
    }
    this.client = new OpenAI({
      baseURL: cfg.baseUrl,
      apiKey,
      defaultHeaders,
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const response = await this.client.chat.completions.create({
      model: this.cfg.model,
      messages: [{ role: "user", content: prompt }],
      temperature: 0,
      max_tokens: 64,
    });
    if (response.choices.length === 0) {
      throw new Error("no choices in response");
    }
    return response.choices[0].message.content ?? "";
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    const stream = await this.client.chat.completions.create({
      model: this.cfg.model,
      messages: [{ role: "user", content: prompt }],
      temperature: 0,
      max_tokens: 64,
      stream: true,
    });
    for await (const chunk of stream) {
      if (chunk.choices.length === 0) {
        continue;
      }
      const delta = chunk.choices[0].delta.content;
      if (delta) {
        yield delta;
      }
    }
  }
}
