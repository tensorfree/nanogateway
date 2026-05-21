// Single entrypoint for every TypeScript e2e client.
//
// Spawned by the Rust harness as:
//
//   npx tsx _harness/runner.ts <client_module>
//
// with cwd set to `tests/e2e/typescript/` so the runner can resolve the
// named client module by relative path (`../<client_module>.ts`).
//
// Environment variables (read here, surfaced to the client via TestConfig):
//
//   NANOGATEWAY_BASE_URL   required. The gateway base URL the SDK should
//                          hit, including any `/v1/proxy/<provider>/...`
//                          suffix the SDK needs.
//   NANOGATEWAY_API_KEY    optional, defaults to "fake-nanogateway-key".
//                          Real provider key (dynamic cell) or
//                          gateway-issued bearer (gateway-auth cell);
//                          ignored in builtin.
//   NANOGATEWAY_MODEL      optional, defaults to `Client.DEFAULT_MODEL`.
//   NANOGATEWAY_PROMPT     optional, defaults to `Client.DEFAULT_PROMPT`.
//   NANOGATEWAY_AUTH_MODE  optional, one of 'builtin' | 'dynamic' |
//                          'gateway-auth'. Defaults to 'builtin'.
//   NANOGATEWAY_STREAM     optional, '1' to drive `sendStreaming`, '0'
//                          (the default) to drive `sendRequest`.
//
// Exit codes:
//
//   0   the client returned a non-empty response.
//   1   the client raised, or the response was empty.
//   2   the harness was misconfigured (missing module arg, missing
//       required env var, etc.).

import type { AuthMode, GatewayClientTest, TestConfig } from "./interface.ts";

const AUTH_MODES: readonly AuthMode[] = ["builtin", "dynamic", "gateway-auth"];

function die(msg: string, code: number): number {
  process.stderr.write(`${msg}\n`);
  return code;
}

interface ClientCtor {
  new (): GatewayClientTest;
  readonly DEFAULT_MODEL?: string;
  readonly DEFAULT_PROMPT?: string;
}

function parseAuthMode(raw: string | undefined): AuthMode | { error: string } {
  const value = raw && raw.length > 0 ? raw : "builtin";
  if ((AUTH_MODES as readonly string[]).includes(value)) {
    return value as AuthMode;
  }
  return {
    error: `NANOGATEWAY_AUTH_MODE must be one of ${AUTH_MODES.join("/")} (got ${JSON.stringify(value)})`,
  };
}

async function main(argv: string[]): Promise<number> {
  if (argv.length !== 1) {
    return die(
      `usage: tsx _harness/runner.ts <client_module>  (got argv=${JSON.stringify(argv)})`,
      2,
    );
  }
  const moduleName = argv[0];

  const baseUrl = process.env.NANOGATEWAY_BASE_URL;
  if (!baseUrl) {
    return die("NANOGATEWAY_BASE_URL is required", 2);
  }

  const authModeResult = parseAuthMode(process.env.NANOGATEWAY_AUTH_MODE);
  if (typeof authModeResult !== "string") {
    return die(authModeResult.error, 2);
  }
  const authMode = authModeResult;

  const streamEnv = process.env.NANOGATEWAY_STREAM ?? "0";
  if (streamEnv !== "0" && streamEnv !== "1") {
    return die(
      `NANOGATEWAY_STREAM must be '0' or '1' (got ${JSON.stringify(streamEnv)})`,
      2,
    );
  }
  const stream = streamEnv === "1";

  let mod: { Client?: ClientCtor };
  try {
    mod = (await import(`../${moduleName}.ts`)) as { Client?: ClientCtor };
  } catch (exc) {
    return die(`failed to import client module ${JSON.stringify(moduleName)}: ${exc}`, 2);
  }

  const ClientCls = mod.Client;
  if (!ClientCls) {
    return die(`module ${JSON.stringify(moduleName)} does not export a \`Client\` class`, 2);
  }

  // Per-Client defaults exist so existing OTEL exact-match tests keep
  // passing without the Rust helper needing to set every env var.
  const defaultModel = ClientCls.DEFAULT_MODEL;
  const defaultPrompt = ClientCls.DEFAULT_PROMPT;

  const model = process.env.NANOGATEWAY_MODEL || defaultModel;
  if (!model) {
    return die(
      `NANOGATEWAY_MODEL is not set and ${moduleName}.Client has no DEFAULT_MODEL`,
      2,
    );
  }
  const prompt = process.env.NANOGATEWAY_PROMPT || defaultPrompt;
  if (!prompt) {
    return die(
      `NANOGATEWAY_PROMPT is not set and ${moduleName}.Client has no DEFAULT_PROMPT`,
      2,
    );
  }
  const apiKey = process.env.NANOGATEWAY_API_KEY || "fake-nanogateway-key";

  const cfg: TestConfig = { baseUrl, apiKey, model, prompt, authMode };

  let response: string;
  try {
    const client = new ClientCls();
    await client.setup(cfg);
    if (stream) {
      // The matrix helper asserts on the full concatenated stream
      // body (substring contains "Tokyo"), so collapsing chunks here
      // keeps clients free of join-boilerplate.
      const chunks: string[] = [];
      for await (const piece of client.sendStreaming(cfg.prompt)) {
        chunks.push(piece);
      }
      response = chunks.join("");
    } else {
      response = await client.sendRequest(cfg.prompt);
    }
  } catch (exc) {
    const name = exc instanceof Error ? exc.constructor.name : "Error";
    const message = exc instanceof Error ? exc.message : String(exc);
    return die(`${moduleName} raised: ${name}: ${message}`, 1);
  }

  if (!response) {
    return die(`${moduleName} returned an empty response`, 1);
  }

  process.stdout.write(`${response}\n`);
  return 0;
}

main(process.argv.slice(2)).then(
  (code) => {
    process.exit(code);
  },
  (err) => {
    process.stderr.write(`runner crashed: ${err}\n`);
    process.exit(1);
  },
);
