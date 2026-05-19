#!/usr/bin/env python3
"""Smoke-test the OpenAI Responses API with a server-side tool — the
managed-agent shape OpenAI now points customers at, replacing Assistants v2.

The Responses API runs the agent loop server-side when given built-in
tools like `web_search` / `file_search` / `computer_use`. From the
client's perspective: one POST `/v1/responses` with `stream=true`, and
the SDK yields events describing what the agent did (web searches,
reasoning, final answer).

Mirrors the shape of the other two smoke tests in this directory:
configurable `--base-url`, prints event-type counts, reads
`OPENAI_API_KEY` from env. Use `--base-url http://localhost:3000/v1/proxy/openai/v1`
to drive through nanogateway.
"""

from __future__ import annotations

import argparse
import os
import sys
import time
import traceback

from openai import OpenAI


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base-url", default=None)
    parser.add_argument(
        "--prompt",
        default="What's the current weather in Tokyo? Use web search and give me a one-sentence answer.",
    )
    args = parser.parse_args()

    api_key = os.environ.get("OPENAI_API_KEY")
    if not api_key:
        print("OPENAI_API_KEY not set", file=sys.stderr)
        return 1

    kw = {"api_key": api_key}
    if args.base_url:
        kw["base_url"] = args.base_url
        print(f"→ base URL: {args.base_url}")
    else:
        print("→ base URL: (default) https://api.openai.com/v1")
    client = OpenAI(**kw)

    print("→ creating streaming response with web_search tool")
    t0 = time.monotonic()
    seen_event_types: dict[str, int] = {}
    final_text_chunks: list[str] = []

    stream = client.responses.create(
        model="gpt-4o-mini",
        tools=[{"type": "web_search"}],
        input=args.prompt,
        stream=True,
    )

    for event in stream:
        ev_type = getattr(event, "type", None) or type(event).__name__
        seen_event_types[ev_type] = seen_event_types.get(ev_type, 0) + 1
        # Final text streams as `response.output_text.delta` events.
        if ev_type == "response.output_text.delta":
            delta = getattr(event, "delta", None)
            if isinstance(delta, str):
                final_text_chunks.append(delta)

    elapsed = time.monotonic() - t0
    final_text = "".join(final_text_chunks).strip()
    print(f"  run finished in {elapsed:.1f}s")
    print(f"  assistant said: {final_text!r}")
    print(f"  event-type counts ({len(seen_event_types)} distinct):")
    for ev_type, count in sorted(seen_event_types.items()):
        print(f"    {count}× {ev_type}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        traceback.print_exc()
        sys.exit(1)
