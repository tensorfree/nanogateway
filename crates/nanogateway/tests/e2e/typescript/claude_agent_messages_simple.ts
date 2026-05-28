// Claude Agent SDK client for the e2e harness.
//
// The `@anthropic-ai/claude-agent-sdk` Node package is a control plane
// that spawns the Claude Code CLI (bundled with the package) as a
// subprocess and communicates with it via JSON over stdin/stdout.
// `query()` returns an async iterable of `SDKMessage` objects
// (assistant text, tool uses, result, etc.).
//
// To route the spawned CLI's API calls through the gateway, we pass
// `ANTHROPIC_BASE_URL` (plus the CLI's disable-* env vars) via
// `Options.env`, which the SDK forwards to the subprocess. Unlike the
// Python SDK (which merges `options.env` over `os.environ`), the
// TypeScript SDK *replaces* `process.env` entirely when `env` is set
// — see `node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs`'s
// `V6 = F6 ? {...F6} : {...process.env}`. So we explicitly spread
// `process.env` ourselves; without that, the CLI's hardcoded startup
// `api.anthropic.com/api/claude_cli/bootstrap` call has no
// `ANTHROPIC_API_KEY` to send and the SDK initialization stalls.
// `HOME` is sandboxed to a fresh tempdir so the CLI's per-user state
// lands somewhere we own.
//
// Tools are disabled (`tools: []`) and `maxTurns: 1` is set so the
// model answers the smoke prompt directly rather than entering an
// autonomous loop.

import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { query, type Options } from "@anthropic-ai/claude-agent-sdk";

import type { GatewayClientTest, TestConfig } from "./_harness/interface.ts";

export class Client implements GatewayClientTest {
  static readonly DEFAULT_MODEL = "claude-haiku-4-5";
  static readonly DEFAULT_PROMPT = "Please respond with only the word 'Hello'.";

  private cfg!: TestConfig;
  private home!: string;

  setup(cfg: TestConfig): void {
    this.cfg = cfg;
    this.home = mkdtempSync(join(tmpdir(), "claude-agent-sdk-test-"));
  }

  private options(): Options {
    return {
      model: this.cfg.model,
      // Empty list disables every built-in tool; the smoke prompt is
      // pure Q&A and doesn't need shell/file access.
      tools: [],
      // One conversational turn is enough for the smoke prompt;
      // without this the SDK can spend multiple turns deliberating.
      maxTurns: 1,
      env: {
        // Spread first so the CLI inherits `ANTHROPIC_API_KEY` (and
        // everything else) from the runner subprocess — see the
        // module comment for why this is required for the TS SDK
        // specifically. The explicit keys below override anything
        // the parent env happens to set for the same names.
        ...process.env,
        // Route the API call through the gateway; the CLI's separate
        // `api.anthropic.com/api/claude_cli/bootstrap` startup call
        // is hardcoded to `api.anthropic.com` and not affected by
        // this. We deliberately *don't* override `ANTHROPIC_API_KEY`
        // — the matrix harness forwarded the real key into the
        // runner env, the spread above propagates it to the CLI, and
        // the bootstrap call needs it. The gateway gets its own real
        // key on the upstream hop.
        ANTHROPIC_BASE_URL: this.cfg.baseUrl,
        HOME: this.home,
        DISABLE_AUTOUPDATER: "1",
        DISABLE_TELEMETRY: "1",
        DISABLE_ERROR_REPORTING: "1",
      },
    };
  }

  async sendRequest(prompt: string): Promise<string> {
    // `SDKResultSuccess.result` carries the final consolidated text
    // answer. Walking `SDKAssistantMessage.message.content` would also
    // work but mixes in intermediate-turn text when `maxTurns > 1`.
    let final: string | undefined;
    for await (const msg of query({ prompt, options: this.options() })) {
      if (msg.type === "result" && msg.subtype === "success") {
        final = msg.result;
      }
    }
    if (final === undefined) {
      throw new Error("query() finished without a successful ResultMessage");
    }
    return final;
  }

  async *sendStreaming(prompt: string): AsyncIterable<string> {
    for await (const msg of query({ prompt, options: this.options() })) {
      if (msg.type === "assistant") {
        for (const block of msg.message.content) {
          if (block.type === "text" && block.text) {
            yield block.text;
          }
        }
      }
    }
  }
}
