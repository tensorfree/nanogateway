// OpenAI Chat Completions client driven through LangChain.js for the e2e
// harness.
//
// Driven by `npx tsx _harness/runner.ts openai_chat_langchain` from the
// otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
// passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's
// builtin `openai` provider routes `/v1/proxy/openai/v1/chat/completions`
// to `api.openai.com/v1/chat/completions` with the resolved bearer token.
//
// LangChain's `ChatOpenAI` wraps OpenAI's official Node SDK under the
// hood, so the on-the-wire request is the standard
// `POST /chat/completions` JSON body — the gateway's OTel attributes
// (`gen_ai.input.messages`, `gen_ai.output.messages`, token counts,
// finish reasons) should match what the OpenAI Python SDK produces for
// the same prompt at the same temperature.

import { ChatOpenAI } from "@langchain/openai";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "gpt-4o-mini";
  static readonly DEFAULT_PROMPT = "Hello from the exact-match test.";

  private cfg!: TestConfig;
  private chat!: ChatOpenAI;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    this.chat = new ChatOpenAI({
      apiKey: cfg.apiKey,
      model: cfg.model,
      temperature: 0,
      maxTokens: 64,
      configuration: {
        baseURL: cfg.baseUrl,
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
}
