// Anthropic Messages client driven through LangChain.js for the e2e
// harness.
//
// Driven by `npx tsx _harness/runner.ts anthropic_chat_langchain`. The
// runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
// gateway's builtin `anthropic` provider routes
// `/v1/proxy/anthropic/v1/messages` to `api.anthropic.com/v1/messages`
// with the resolved API key.
//
// LangChain's `ChatAnthropic` wraps the official `@anthropic-ai/sdk`
// under the hood. The Anthropic SDK natively sends `x-api-key`; the
// gateway strips that header and re-signs upstream with its own
// `ANTHROPIC_API_KEY`. The extra `Authorization: Bearer ...` default
// header (injected via `clientOptions.defaultHeaders`) is what the
// gateway uses for its client-side workspace-bearer check
// (gateway-auth cell); in builtin mode the gateway ignores it. For
// the dynamic cell the client additionally sends
// `nanogateway-dynamic-anthropic_api_key`, which `proxy-dynamic.toml`
// substitutes into the upstream `x-api-key` header, and intentionally
// passes a fake `apiKey` to the SDK so the outbound `x-api-key` is a
// known-bad value — if the gateway's `x-api-key` strip or its dynamic
// override regresses, the test fails loudly instead of silently
// passing.

import { ChatAnthropic } from "@langchain/anthropic";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "claude-haiku-4-5";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private chat!: ChatAnthropic;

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
    this.chat = new ChatAnthropic({
      apiKey: sdkApiKey,
      model: cfg.model,
      anthropicApiUrl: cfg.baseUrl,
      temperature: 0,
      maxTokens: 64,
      clientOptions: {
        defaultHeaders: headers,
      },
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const response = await this.chat.invoke([{ role: "user", content: prompt }]);
    const content = response.content;
    if (typeof content !== "string") {
      throw new Error(
        `expected string content from ${this.cfg.model}, got ${typeof content}`,
      );
    }
    return content;
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    // Same shape as `openai_chat_langchain.ts`: `.stream()` yields
    // `AIMessageChunk` whose `content` is a string for vanilla text
    // deltas or an array of content blocks for richer messages. For
    // chat-completion text we only need the string path.
    const stream = await this.chat.stream([{ role: "user", content: prompt }]);
    for await (const chunk of stream) {
      const piece = chunk.content;
      if (typeof piece === "string" && piece.length > 0) {
        yield piece;
      }
    }
  }
}
