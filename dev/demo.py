#!/usr/bin/env python3
"""Drive sample requests through a locally-running nanogateway and point at
the Phoenix viewer for inspection.

Flow (each step is a no-op if its precondition is already satisfied):

  1. Bring up the Phoenix container via `docker compose --profile dev up -d
     phoenix`. Idempotent — re-running this script while Phoenix is already
     up does nothing.
  2. Poll Phoenix at http://localhost:6006/healthz until healthy (or fail
     loudly after 30s).
  3. Poll the gateway at http://localhost:3000 (or the URL passed via
     `--gateway-url`) until it responds. If it doesn't, print the env vars
     the user should export when starting `cargo run` so spans land in
     Phoenix, and exit non-zero.
  4. Fire a handful of representative requests — non-streaming chat,
     streaming chat, and an embedding — against whichever provider routes
     resolve (built-in providers register only when their API keys are set,
     so unconfigured providers are skipped with a printed note rather than
     failing the run).
  5. Print the Phoenix UI URL.

This script intentionally does NOT start the gateway. The user is presumed
to be running `cargo run` (or a built binary) in a separate terminal with
the OTLP env vars set; this script only verifies that setup and exercises
it. Wrapping the gateway lifetime in Python would make the demo more
brittle (process management, port conflicts, signal handling) without
making the dev loop meaningfully faster.

Run with `uv run dev/demo.py` from the repo root. `uv sync --project dev`
ahead of time if you want to pre-install the SDK deps.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from typing import Callable

# Phoenix's OTLP HTTP endpoint shares the UI port (6006); the gateway should
# be configured with `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:6006/v1/traces`.
PHOENIX_UI_URL = "http://localhost:6006"
PHOENIX_HEALTHZ_URL = f"{PHOENIX_UI_URL}/healthz"
DEFAULT_GATEWAY_URL = "http://localhost:3000"


# =============================================================================
# Phoenix lifecycle
# =============================================================================


def bring_up_phoenix() -> None:
    """Run `docker compose --profile dev up -d phoenix` from the repo root.

    Idempotent: compose treats an already-running container as a no-op
    and exits 0. We capture stderr so the (chatty) compose progress
    output doesn't drown the rest of the demo's prints.
    """
    print("→ ensuring Phoenix is running (docker compose --profile dev up -d phoenix)")
    result = subprocess.run(
        ["docker", "compose", "--profile", "dev", "up", "-d", "phoenix"],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        print(result.stderr, file=sys.stderr)
        raise SystemExit(
            "  Phoenix failed to start. Is docker running? "
            "Run `docker compose --profile dev up phoenix` directly to see the error.",
        )


def wait_for_phoenix(timeout_s: float = 30.0) -> None:
    """Poll the healthz endpoint until Phoenix is ready or `timeout_s` elapses."""
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(PHOENIX_HEALTHZ_URL, timeout=1) as resp:
                if resp.status == 200:
                    return
        except (urllib.error.URLError, ConnectionError):
            pass
        time.sleep(0.5)
    raise SystemExit(
        f"  Phoenix didn't become healthy within {timeout_s:.0f}s "
        f"at {PHOENIX_HEALTHZ_URL}.",
    )


# =============================================================================
# Gateway readiness
# =============================================================================


def wait_for_gateway(gateway_url: str, timeout_s: float = 5.0) -> bool:
    """Probe the gateway. Returns True if it responds to any path within
    `timeout_s`, False otherwise.

    We don't assert on the status code — the gateway returns 404 for
    unknown paths but it's still "up" for the purposes of this script.
    Connection-refused means it's not running.
    """
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            urllib.request.urlopen(gateway_url, timeout=0.5)
            return True
        except urllib.error.HTTPError:
            # 4xx/5xx is still "the gateway is listening" — good enough.
            return True
        except (urllib.error.URLError, ConnectionError):
            pass
        time.sleep(0.25)
    return False


def print_gateway_setup_hint(gateway_url: str) -> None:
    """Print the env-var dance the user should run in another terminal.

    Used when the gateway isn't responding — saves the user a docs trip.
    """
    print(
        f"\n  No gateway at {gateway_url}. Start it in another terminal with:\n\n"
        f"    OTEL_EXPORTER_OTLP_ENDPOINT={PHOENIX_UI_URL}/v1/traces \\\n"
        f"    OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf \\\n"
        f"    OTEL_SERVICE_NAME=nanogateway-dev \\\n"
        f"    cargo run\n\n"
        f"  Then re-run this script.",
    )


# =============================================================================
# Sample requests
# =============================================================================
#
# Each request shape is wrapped so we can register it conditionally based
# on whether its provider's API key is set. The gateway itself skips
# built-in providers whose creds are missing, so calling an unconfigured
# route would 404 — better to short-circuit here with a clear print.


@dataclass(frozen=True)
class Sample:
    name: str
    run: Callable[[str], None]  # arg: gateway base URL (no trailing slash)


def _openai_chat_sample(gateway_url: str) -> None:
    """Non-streaming OpenAI Chat Completions — exercises the request +
    response parser path."""
    from openai import OpenAI

    client = OpenAI(
        base_url=f"{gateway_url}/openai/v1",
        api_key="fake-nanogateway-key",  # The real key is applied by the gateway.
    )
    resp = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[{"role": "user", "content": "Say hi in one short sentence."}],
        max_tokens=32,
    )
    print(f"    openai chat: {resp.choices[0].message.content!r}")


def _openai_chat_streaming_sample(gateway_url: str) -> None:
    """Streaming OpenAI Chat — exercises the SSE aggregator on the
    response path."""
    from openai import OpenAI

    client = OpenAI(
        base_url=f"{gateway_url}/openai/v1",
        api_key="fake-nanogateway-key",
    )
    stream = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[{"role": "user", "content": "Count to three."}],
        max_tokens=32,
        stream=True,
    )
    chunks = [c.choices[0].delta.content or "" for c in stream if c.choices]
    print(f"    openai stream: {''.join(chunks)!r}")


def _anthropic_messages_sample(gateway_url: str) -> None:
    """Non-streaming Anthropic Messages — different parser, different
    `gen_ai.provider.name`, so Phoenix renders this as a separate
    provider entry."""
    from anthropic import Anthropic

    client = Anthropic(
        base_url=f"{gateway_url}/anthropic",
        api_key="fake-nanogateway-key",
    )
    resp = client.messages.create(
        model="claude-haiku-4-5",
        messages=[{"role": "user", "content": "Say hi in one short sentence."}],
        max_tokens=32,
    )
    text = resp.content[0].text if resp.content else "<empty>"
    print(f"    anthropic: {text!r}")


SAMPLES: list[Sample] = [
    Sample("openai chat (non-streaming)", _openai_chat_sample),
    Sample("openai chat (streaming)", _openai_chat_streaming_sample),
    Sample("anthropic messages (non-streaming)", _anthropic_messages_sample),
]


def run_samples(gateway_url: str) -> tuple[int, int]:
    """Fire every sample. Returns `(succeeded, failed)`.

    We don't pre-skip based on the demo process's environment: in the
    two-terminal flow the user typically sets API keys in the shell that
    runs `cargo run`, not in the shell that runs this script, so a local
    env check would skip everything even when the gateway can serve the
    requests. Just try, and surface failures.

    Per-sample errors are isolated — a 4xx or SDK error on one sample
    is printed and the rest still run, so one misconfigured provider
    doesn't hide the rest of the trace coverage. Errored requests are
    *still useful*: they show up in Phoenix as error spans.
    """
    succeeded = 0
    failed = 0
    for sample in SAMPLES:
        print(f"  running '{sample.name}'")
        try:
            sample.run(gateway_url)
            succeeded += 1
        except Exception as e:
            # Common cases:
            #   - 404 "unknown provider" — the gateway's env didn't carry
            #     this provider's API key at startup, so the provider was
            #     never registered.
            #   - 401 — gateway forwarded but the upstream rejected the key.
            # Either way, the *gateway's* terminal is where the fix lives.
            print(f"    error: {e}")
            failed += 1
    return succeeded, failed


# =============================================================================
# Entry point
# =============================================================================


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--gateway-url",
        default=DEFAULT_GATEWAY_URL,
        help=f"Base URL of the running gateway (default: {DEFAULT_GATEWAY_URL}).",
    )
    parser.add_argument(
        "--no-phoenix",
        action="store_true",
        help="Skip bringing up the Phoenix container (assume it's running).",
    )
    args = parser.parse_args()

    if not args.no_phoenix:
        bring_up_phoenix()
        wait_for_phoenix()
        print(f"✓ Phoenix ready at {PHOENIX_UI_URL}")

    print(f"→ probing gateway at {args.gateway_url}")
    if not wait_for_gateway(args.gateway_url):
        print_gateway_setup_hint(args.gateway_url)
        return 1
    print(f"✓ gateway responding at {args.gateway_url}")

    print("→ firing sample requests")
    succeeded, failed = run_samples(args.gateway_url)
    if succeeded == 0 and failed > 0:
        print(
            "\n  All samples errored. Likely the gateway's terminal is missing "
            "API keys — set OPENAI_API_KEY and/or ANTHROPIC_API_KEY in the shell "
            "that runs `cargo run`, then restart the gateway.",
        )

    print(f"\n✓ Done. View spans at {PHOENIX_UI_URL}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
