// Google AI Studio `generateContent` client for the e2e harness.
//
// Driven by `npx tsx _harness/runner.ts google_ai_studio_generate_simple`.
// The runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`, the
// model id via `NANOGATEWAY_MODEL`, and the api key (a placeholder in
// builtin / a gateway-issued workspace bearer in gateway-auth / the real
// Gemini key in dynamic) via `NANOGATEWAY_API_KEY`.
//
// Uses the `@google/genai` SDK in AI Studio mode (no `vertexai: true`).
// The SDK natively sends the api key as `x-goog-api-key`. Auth-mode
// behavior mirrors `google_ai_studio_generate_simple.py`:
//
// - `builtin`: gateway resolves `x-goog-api-key` from its own
//   `GEMINI_API_KEY` env; the SDK's outbound key is ignored. We still
//   send `Authorization: Bearer <placeholder>` for header-shape parity
//   with the gateway-auth cell.
// - `gateway-auth`: the gateway's auth middleware checks
//   `Authorization: Bearer <workspace-key>` — injected via
//   `httpOptions.headers`.
// - `dynamic`: the gateway resolves `x-goog-api-key` from the inbound
//   `nanogateway-dynamic-gemini_api_key` header. The client self-supplies
//   the real Gemini key via that header and intentionally passes a fake
//   `apiKey` to the SDK so the outbound `x-goog-api-key` is a
//   known-bad value — if the gateway's dynamic override regresses and
//   the SDK's header reaches upstream, the upstream returns 401 and the
//   test fails loudly rather than passing via a silent env-fallback.

import { GoogleGenAI } from "@google/genai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

// `thinkingBudget: 0` disables reasoning on the Gemini 2.5 / 3 families
// that support it. Without this, the model spends its output budget on
// hidden reasoning tokens before emitting any user-visible text (so a
// tight `maxOutputTokens: 64` returns zero text parts under
// `finishReason: "length"`).
const GENERATE_CONFIG = {
  temperature: 0,
  maxOutputTokens: 64,
  thinkingConfig: { thinkingBudget: 0 },
};

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "gemini-2.5-flash";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private client!: GoogleGenAI;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    let headers: Record<string, string>;
    let sdkApiKey: string;
    if (cfg.authMode === "dynamic") {
      // Send the real key only via the dynamic header; pass a fake
      // `apiKey` to the SDK so the outbound `x-goog-api-key` is a
      // known-bad value. The gateway's dynamic resolution must replace
      // it; if it doesn't, upstream returns 401 — better than silently
      // passing via an env-var fallback.
      headers = { "nanogateway-dynamic-gemini_api_key": cfg.apiKey };
      sdkApiKey = "fake-not-a-real-gemini-key";
    } else {
      headers = { Authorization: `Bearer ${cfg.apiKey}` };
      sdkApiKey = cfg.apiKey;
    }
    this.client = new GoogleGenAI({
      apiKey: sdkApiKey,
      httpOptions: {
        baseUrl: cfg.baseUrl,
        headers,
      },
    });
  }

  async sendRequest(prompt: string): Promise<string> {
    const response = await this.client.models.generateContent({
      model: this.cfg.model,
      contents: prompt,
      config: GENERATE_CONFIG,
    });
    // Parse `candidates[0].content.parts` directly rather than using
    // the `.text` convenience accessor: `.text` can be undefined for
    // responses that consist only of non-text parts. Mirrors the
    // defensive shape of `google_ai_studio_generate_simple.py`.
    const candidates = response.candidates;
    if (!candidates || candidates.length === 0) {
      throw new Error(`no candidates in response: ${JSON.stringify(response)}`);
    }
    const parts = candidates[0]?.content?.parts;
    if (!parts) return "";
    return parts.map((p) => p.text ?? "").join("");
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    // Same defensive parts-level parsing as `sendRequest`. Each chunk
    // can have multiple parts; only yield ones with text.
    const stream = await this.client.models.generateContentStream({
      model: this.cfg.model,
      contents: prompt,
      config: GENERATE_CONFIG,
    });
    for await (const chunk of stream) {
      const parts = chunk.candidates?.[0]?.content?.parts;
      if (!parts) continue;
      for (const part of parts) {
        if (part.text) {
          yield part.text;
        }
      }
    }
  }
}
