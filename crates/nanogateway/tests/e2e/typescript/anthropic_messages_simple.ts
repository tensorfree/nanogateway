// Anthropic Messages client for the e2e harness.
//
// Driven by `npx tsx _harness/runner.ts anthropic_messages_simple`. The
// runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
// Anthropic SDK appends `/v1/messages` itself, so the URL should
// include only the `/v1/proxy/anthropic` prefix.
//
// The Anthropic SDK natively authenticates via `x-api-key`. The gateway
// strips that header and re-signs upstream with its own
// `ANTHROPIC_API_KEY`. The extra `Authorization: Bearer ...` default
// header is what the gateway uses for its own client-side
// workspace-bearer check (gateway-auth cell). In builtin mode the
// gateway ignores it. For the dynamic cell the client additionally
// sends `nanogateway-dynamic-anthropic_api_key`, which
// `proxy-dynamic.toml` substitutes into the upstream `x-api-key`
// header.

import Anthropic from "@anthropic-ai/sdk";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "claude-haiku-4-5";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private client!: Anthropic;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    const headers: Record<string, string> = {
      Authorization: `Bearer ${cfg.apiKey}`,
    };
    if (cfg.authMode === "dynamic") {
      headers["nanogateway-dynamic-anthropic_api_key"] = cfg.apiKey;
    }
    this.client = new Anthropic({
      baseURL: cfg.baseUrl,
      apiKey: cfg.apiKey,
      defaultHeaders: headers,
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const response = await this.client.messages.create({
      model: this.cfg.model,
      messages: [{ role: "user", content: prompt }],
      max_tokens: 64,
    });
    // Anthropic's `Message.content` is an array of typed content blocks
    // (text, tool_use, etc.); chat-completion text responses only ever
    // emit `text` blocks. Filter to those and concatenate.
    const parts = response.content
      .filter((block): block is Anthropic.TextBlock => block.type === "text")
      .map((block) => block.text);
    return parts.join("");
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    // `messages.stream` yields typed `MessageStreamEvent`s; the text
    // deltas live on `content_block_delta` events with a `text_delta`
    // inner type. Other event types (`message_start`,
    // `content_block_start`, usage-only `message_delta`, etc.) carry no
    // user-visible text, so we filter them out.
    const stream = this.client.messages.stream({
      model: this.cfg.model,
      messages: [{ role: "user", content: prompt }],
      max_tokens: 64,
    });
    for await (const event of stream) {
      if (
        event.type === "content_block_delta" &&
        event.delta.type === "text_delta"
      ) {
        yield event.delta.text;
      }
    }
  }
}
