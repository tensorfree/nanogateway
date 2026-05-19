#!/usr/bin/env python3
"""Smoke-test the OpenAI Assistants API v2 — the OpenAI half of #137.

Mirrors `smoke.py` (Anthropic Managed Agents) so the two experiments
have the same shape: create assistant → create thread → add message →
start a streaming run → consume the SSE event stream until terminal.

Configurable base URL via `--base-url` to drive requests through
nanogateway instead of `api.openai.com` directly.

Reads `OPENAI_API_KEY` from env. Notes the OpenAI Assistants v2 beta
status: the SDK sets `OpenAI-Beta: assistants=v2` automatically.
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
        default="Say hi in one short sentence and explain briefly why I should drink water.",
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

    print("→ creating assistant")
    t0 = time.monotonic()
    assistant = client.beta.assistants.create(
        name="nanogateway-smoke-assistant",
        model="gpt-4o-mini",
        instructions="You are a concise, helpful assistant. Reply briefly.",
    )
    print(f"  assistant.id = {assistant.id}  ({time.monotonic() - t0:.2f}s)")

    print("→ creating thread")
    t0 = time.monotonic()
    thread = client.beta.threads.create()
    print(f"  thread.id = {thread.id}  ({time.monotonic() - t0:.2f}s)")

    print("→ adding user message")
    t0 = time.monotonic()
    client.beta.threads.messages.create(
        thread_id=thread.id,
        role="user",
        content=args.prompt,
    )
    print(f"  message added  ({time.monotonic() - t0:.2f}s)")

    print("→ starting streaming run")
    t0 = time.monotonic()
    seen_event_types: dict[str, int] = {}
    final_text_chunks: list[str] = []

    with client.beta.threads.runs.stream(
        thread_id=thread.id,
        assistant_id=assistant.id,
    ) as stream:
        for event in stream:
            ev_type = getattr(event, "event", None) or type(event).__name__
            seen_event_types[ev_type] = seen_event_types.get(ev_type, 0) + 1
            # The SDK exposes text-delta events with `.data` carrying
            # the partial message; collect them so we can print the
            # final assembled message at the end.
            data = getattr(event, "data", None)
            if data is not None and hasattr(data, "delta"):
                # MessageDeltaEvent: data.delta.content[].text.value
                for block in getattr(data.delta, "content", []) or []:
                    text = getattr(block, "text", None)
                    if text is not None:
                        v = getattr(text, "value", None)
                        if v:
                            final_text_chunks.append(v)

    elapsed = time.monotonic() - t0
    final_text = "".join(final_text_chunks).strip()
    print(f"  run finished in {elapsed:.1f}s")
    print(f"  assistant said: {final_text!r}")
    print(f"  event-type counts ({len(seen_event_types)} distinct):")
    for ev_type, count in sorted(seen_event_types.items()):
        print(f"    {count}× {ev_type}")

    # Best-effort cleanup so a long-lived account doesn't accumulate
    # smoke-test assistants. Threads auto-expire; assistants persist.
    try:
        client.beta.assistants.delete(assistant.id)
    except Exception:
        pass

    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        traceback.print_exc()
        sys.exit(1)
