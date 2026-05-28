// OpenAI Chat Completions client driven through Mastra for the e2e
// harness.
//
// Driven by `npx tsx _harness/runner.ts openai_chat_mastra`. The runner
// passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's
// builtin `openai` provider routes
// `/v1/proxy/openai/v1/chat/completions` to
// `api.openai.com/v1/chat/completions` with the resolved bearer token.
//
// Mastra is a TypeScript agent framework that wraps the Vercel AI SDK.
// We build an `@ai-sdk/openai` provider pointed at our gateway
// (identical to `openai_chat_vercel_ai.ts`), hand the resulting model
// to a Mastra `Agent`, then call `agent.generate()` / `agent.stream()`.
// The underlying HTTP client sends `Authorization: Bearer <apiKey>`
// natively, which is what the gateway's auth middleware checks in the
// gateway-auth cell. For the dynamic cell the client self-supplies
// the real OpenAI key via the `nanogateway-dynamic-openai_api_key`
// header and intentionally passes a fake `apiKey` to the SDK so the
// outbound `Authorization: Bearer` is a known-bad value — if the
// gateway's dynamic override regresses and falls back to the SDK
// auth header, the test fails loudly instead of silently passing.

import { Agent } from "@mastra/core/agent";
import { createOpenAI } from "@ai-sdk/openai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "gpt-4o-mini";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private agent!: Agent;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    const headers: Record<string, string> = {};
    let sdkApiKey = cfg.apiKey;
    if (cfg.authMode === "dynamic") {
      headers["nanogateway-dynamic-openai_api_key"] = cfg.apiKey;
      sdkApiKey = "fake-not-a-real-openai-key";
    }
    const provider = createOpenAI({
      apiKey: sdkApiKey,
      baseURL: cfg.baseUrl,
      headers,
    });
    this.agent = new Agent({
      id: "nanogateway-e2e-openai",
      name: "nanogateway-e2e-openai",
      instructions: "Answer the user's question directly and concisely.",
      // `provider(model)` defaults to the Responses API in
      // `@ai-sdk/openai` v3 (returns a `createResponsesModel`), so the
      // bare-callable form would route this cell to `/v1/responses`.
      // This cell is named and scoped for chat completions, so use the
      // explicit `.chat()` factory which routes to
      // `/v1/chat/completions`.
      model: provider.chat(cfg.model),
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const result = await this.agent.generate(prompt);
    return result.text;
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    // `agent.stream()` returns a stream object whose `textStream` is
    // an `AsyncIterable<string>` of incremental text deltas — same
    // shape as the Vercel AI SDK's `streamText`, since Mastra wraps
    // it underneath.
    const stream = await this.agent.stream(prompt);
    for await (const chunk of stream.textStream) {
      if (chunk.length > 0) {
        yield chunk;
      }
    }
  }
}
