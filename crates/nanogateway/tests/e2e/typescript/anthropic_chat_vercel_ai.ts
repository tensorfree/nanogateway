// Anthropic Messages client driven through the Vercel AI SDK
// (`ai` + `@ai-sdk/anthropic`) for the e2e harness.
//
// Driven by `npx tsx _harness/runner.ts anthropic_chat_vercel_ai`. The
// runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
// gateway's builtin `anthropic` provider routes
// `/v1/proxy/anthropic/v1/messages` to `api.anthropic.com/v1/messages`
// with the resolved API key.
//
// `createAnthropic` builds a provider factory pointed at our gateway.
// The Anthropic SDK natively authenticates via `x-api-key`; the gateway
// strips that header and re-signs upstream with its own
// `ANTHROPIC_API_KEY`. The extra `Authorization: Bearer ...` header
// (passed via the factory's `headers` option) is what the gateway uses
// for its client-side workspace-bearer check (gateway-auth cell); in
// builtin mode the gateway ignores it. For the dynamic cell the client
// self-supplies the real Anthropic key via the
// `nanogateway-dynamic-anthropic_api_key` header and intentionally
// passes a fake `apiKey` to the SDK so the outbound `x-api-key` is a
// known-bad value — if the gateway's `x-api-key` strip or its dynamic
// override regresses, the test fails loudly instead of silently
// passing.

import { createAnthropic } from "@ai-sdk/anthropic";
import { generateText, streamText } from "ai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "claude-haiku-4-5";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private model!: ReturnType<ReturnType<typeof createAnthropic>>;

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
    this.model = provider(cfg.model);
  }

  async sendRequest(prompt: string): Promise<string> {
    const { text } = await generateText({
      model: this.model,
      prompt,
      temperature: 0,
      maxOutputTokens: 64,
    });
    return text;
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    const result = streamText({
      model: this.model,
      prompt,
      temperature: 0,
      maxOutputTokens: 64,
    });
    for await (const chunk of result.textStream) {
      if (chunk.length > 0) {
        yield chunk;
      }
    }
  }
}
