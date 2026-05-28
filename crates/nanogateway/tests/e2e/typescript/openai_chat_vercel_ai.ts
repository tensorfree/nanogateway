// OpenAI Chat Completions client driven through the Vercel AI SDK
// (`ai` + `@ai-sdk/openai`) for the e2e harness.
//
// Driven by `npx tsx _harness/runner.ts openai_chat_vercel_ai`. The
// runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
// gateway's builtin `openai` provider routes
// `/v1/proxy/openai/v1/chat/completions` to
// `api.openai.com/v1/chat/completions` with the resolved bearer token.
//
// `createOpenAI` builds a provider factory pointed at our gateway. The
// underlying HTTP client sends `Authorization: Bearer <apiKey>`
// natively, which is exactly what the gateway's auth middleware checks
// in the gateway-auth cell — no header injection needed. For the
// dynamic cell the client self-supplies the real OpenAI key via the
// `nanogateway-dynamic-openai_api_key` header and intentionally passes
// a fake `apiKey` to the SDK so the outbound `Authorization: Bearer`
// is a known-bad value — if the gateway's dynamic override regresses
// and falls back to the SDK auth header, the test fails loudly
// instead of silently passing.

import { createOpenAI } from "@ai-sdk/openai";
import { generateText, streamText } from "ai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "gpt-4o-mini";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private model!: ReturnType<ReturnType<typeof createOpenAI>>;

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
    // `provider(model)` defaults to the Responses API in `@ai-sdk/openai`
    // v3 (returns a `createResponsesModel`), so the bare-callable form
    // would route this cell to `/v1/responses`. This cell is named and
    // scoped for chat completions, so use the explicit `.chat()`
    // factory which routes to `/v1/chat/completions`.
    this.model = provider.chat(cfg.model);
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
    // `streamText` returns synchronously; its `.textStream` is an
    // `AsyncIterable<string>` of incremental text deltas. Yield those
    // directly.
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
