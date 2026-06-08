// Anthropic Messages client driven through Mastra for the e2e
// harness.
//
// Driven by `npx tsx _harness/runner.ts anthropic_chat_mastra`. The
// runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
// gateway's builtin `anthropic` provider routes
// `/v1/proxy/anthropic/v1/messages` to `api.anthropic.com/v1/messages`
// with the resolved API key.
//
// Mastra is a TypeScript agent framework that wraps the Vercel AI SDK.
// We build an `@ai-sdk/anthropic` provider pointed at our gateway
// (identical to `anthropic_chat_vercel_ai.ts`), hand the resulting
// model to a Mastra `Agent`, then call `agent.generate()` /
// `agent.stream()`. The Anthropic SDK natively authenticates via
// `x-api-key`; the gateway strips that header and re-signs upstream
// with its own `ANTHROPIC_API_KEY`. The extra `Authorization: Bearer
// ...` header (passed via the factory's `headers` option) is what the
// gateway uses for its client-side workspace-bearer check
// (gateway-auth cell); in builtin mode the gateway ignores it. For
// the dynamic cell the client self-supplies the real Anthropic key
// via the `nanogateway-dynamic-anthropic_api_key` header and
// intentionally passes a fake `apiKey` to the SDK so the outbound
// `x-api-key` is a known-bad value — if the gateway's `x-api-key`
// strip or its dynamic override regresses, the test fails loudly
// instead of silently passing.

import { Agent } from "@mastra/core/agent";
import { createAnthropic } from "@ai-sdk/anthropic";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "claude-haiku-4-5";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private agent!: Agent;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    const headers: Record<string, string> = {
      Authorization: `Bearer ${cfg.apiKey}`,
    };
    let sdkApiKey = cfg.apiKey;
    if (cfg.authMode === "dynamic") {
      headers["nanogateway-dynamic-anthropic_api_key"] = cfg.apiKey;
      sdkApiKey = "fake-not-a-real-anthropic-key";
    }
    const provider = createAnthropic({
      apiKey: sdkApiKey,
      baseURL: cfg.baseUrl,
      headers,
    });
    this.agent = new Agent({
      id: "nanogateway-e2e-anthropic",
      name: "nanogateway-e2e-anthropic",
      instructions: "Answer the user's question directly and concisely.",
      model: provider(cfg.model),
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const result = await this.agent.generate(prompt);
    return result.text;
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    const stream = await this.agent.stream(prompt);
    for await (const chunk of stream.textStream) {
      if (chunk.length > 0) {
        yield chunk;
      }
    }
  }
}
