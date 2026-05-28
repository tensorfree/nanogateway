"""Claude Agent SDK client for the e2e harness.

The `claude-agent-sdk` Python package is a control plane that spawns
the Claude Code CLI (bundled with the wheel) as a subprocess and
communicates with it via JSON over stdin/stdout. `query()` returns an
async iterator of `Message` objects (assistant text, tool uses, result,
etc.).

To route the spawned CLI's API calls through the gateway, we pass
`ANTHROPIC_BASE_URL` (plus the CLI's disable-* env vars) via
`ClaudeAgentOptions.env`, which the SDK forwards to the subprocess.
`HOME` is sandboxed to a fresh tempdir so the CLI's per-user state
lands somewhere we own rather than the runner's real home.

Tools are disabled (`tools=[]`) and `max_turns=1` is set so the model
answers the smoke prompt directly rather than entering an autonomous
loop — the gateway-routing signal this test cares about doesn't depend
on agentic behavior.
"""

import tempfile
from collections.abc import Iterator

import anyio
from claude_agent_sdk import (
    AssistantMessage,
    ClaudeAgentOptions,
    ResultMessage,
    TextBlock,
    query,
)

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "claude-haiku-4-5"
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        # Sandbox the spawned CLI's `$HOME` so per-user state lands in
        # a tempdir we own.
        self._home = tempfile.mkdtemp(prefix="claude-agent-sdk-test-")

    def _options(self) -> ClaudeAgentOptions:
        return ClaudeAgentOptions(
            model=self._cfg.model,
            # An empty list disables every built-in tool; the smoke
            # prompt is pure Q&A and doesn't need shell/file access.
            tools=[],
            # One conversational turn is enough for the smoke prompt;
            # without this the SDK can spend multiple turns deliberating.
            max_turns=1,
            env={
                # Route the API call through the gateway; the CLI's
                # separate `api.anthropic.com/api/claude_cli/bootstrap`
                # startup call is hardcoded to `api.anthropic.com` and
                # not affected by this.
                "ANTHROPIC_BASE_URL": self._cfg.base_url,
                # Deliberately *not* overriding `ANTHROPIC_API_KEY`.
                # The SDK merges this `env` over `os.environ`, so the
                # CLI inherits the real `ANTHROPIC_API_KEY` the matrix
                # harness forwarded into the runner subprocess.
                # Overriding to the matrix's placeholder bearer would
                # cause the bootstrap call (which uses `x-api-key` on
                # the inherited value) to fail behind CI's caching
                # MITM. The gateway still gets its own real key on the
                # upstream hop.
                "HOME": self._home,
                "DISABLE_AUTOUPDATER": "1",
                "DISABLE_TELEMETRY": "1",
                "DISABLE_ERROR_REPORTING": "1",
            },
        )

    def send_request(self, prompt: str) -> str:
        async def _run() -> str:
            # `ResultMessage.result` carries the final consolidated text
            # answer. Walking `AssistantMessage.content` blocks would
            # also work but mixes in intermediate-turn text when
            # `max_turns > 1`.
            final: str | None = None
            async for message in query(prompt=prompt, options=self._options()):
                if isinstance(message, ResultMessage) and message.result:
                    final = message.result
            if final is None:
                raise RuntimeError("query() finished without a ResultMessage.result")
            return final

        return anyio.run(_run)

    def send_streaming(self, prompt: str) -> Iterator[str]:
        async def _drain() -> list[str]:
            chunks: list[str] = []
            async for message in query(prompt=prompt, options=self._options()):
                if isinstance(message, AssistantMessage):
                    for block in message.content:
                        if isinstance(block, TextBlock):
                            chunks.append(block.text)
            return chunks

        # The runner collects all yields then concatenates, so batching
        # here vs. yielding incrementally doesn't change the assertion.
        # Drain the async iterator fully and return a sync iterator over
        # the collected text blocks.
        return iter(anyio.run(_drain))
