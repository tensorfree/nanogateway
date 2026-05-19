#!/usr/bin/env python3
"""Smoke-test the Claude Managed Agents API.

Configurable base URL: pass `--base-url http://localhost:3000/v1/proxy/anthropic`
to drive the request through nanogateway instead of directly to Anthropic.

Reads `ANTHROPIC_API_KEY` from env. Prints what it does step-by-step so a
proxy failure surfaces at the exact operation that broke.
"""

from __future__ import annotations

import argparse
import os
import sys
import time
import traceback

from anthropic import Anthropic


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base-url", default=None)
    parser.add_argument(
        "--prompt",
        default="Write a Python script that prints the first 5 Fibonacci numbers, run it, and tell me the output.",
    )
    args = parser.parse_args()

    api_key = os.environ.get("ANTHROPIC_API_KEY")
    if not api_key:
        print("ANTHROPIC_API_KEY not set", file=sys.stderr)
        return 1

    kw = {"api_key": api_key}
    if args.base_url:
        kw["base_url"] = args.base_url
        print(f"→ base URL: {args.base_url}")
    else:
        print("→ base URL: (default) https://api.anthropic.com")
    client = Anthropic(**kw)

    print("→ creating agent")
    t0 = time.monotonic()
    agent = client.beta.agents.create(
        name="nanogateway-smoke-agent",
        model="claude-haiku-4-5",
        system="You are a brief, focused agent. Reply with concise text.",
        tools=[{"type": "agent_toolset_20260401"}],
    )
    print(f"  agent.id = {agent.id}  ({time.monotonic() - t0:.2f}s)")

    print("→ creating environment")
    t0 = time.monotonic()
    environment = client.beta.environments.create(
        name="nanogateway-smoke-env",
        config={"type": "cloud", "networking": {"type": "unrestricted"}},
    )
    print(f"  environment.id = {environment.id}  ({time.monotonic() - t0:.2f}s)")

    print("→ creating session")
    t0 = time.monotonic()
    session = client.beta.sessions.create(
        agent=agent.id,
        environment_id=environment.id,
        title="nanogateway smoke",
    )
    print(f"  session.id = {session.id}  ({time.monotonic() - t0:.2f}s)")

    print("→ opening event stream + sending user message")
    t0 = time.monotonic()
    with client.beta.sessions.events.stream(session.id) as stream:
        client.beta.sessions.events.send(
            session.id,
            events=[
                {
                    "type": "user.message",
                    "content": [{"type": "text", "text": args.prompt}],
                }
            ],
        )

        seen_event_types: dict[str, int] = {}
        for event in stream:
            seen_event_types[event.type] = seen_event_types.get(event.type, 0) + 1
            if event.type == "agent.message":
                for block in event.content:
                    if getattr(block, "type", None) == "text":
                        print(block.text, end="", flush=True)
            elif event.type == "agent.tool_use":
                print(f"\n[tool: {event.name}]", flush=True)
            elif event.type == "session.status_idle":
                print("\n[idle]", flush=True)
                break

    elapsed = time.monotonic() - t0
    print()
    print(f"→ session finished in {elapsed:.1f}s")
    print(f"→ event-type counts: {seen_event_types}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        traceback.print_exc()
        sys.exit(1)
