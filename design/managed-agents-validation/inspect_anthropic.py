#!/usr/bin/env python3
"""Run a minimal Managed Agents session and dump everything we can see:
session object after completion, every event payload from the stream.

Goal: find every field that mentions tokens / usage / cost / metrics —
both at the session level and inside individual SSE events.
"""

import json
import os
import sys

from anthropic import Anthropic


def dump(label, obj):
    print(f"\n===== {label} =====")
    if hasattr(obj, "model_dump"):
        print(json.dumps(obj.model_dump(), indent=2, default=str))
    else:
        print(json.dumps(obj, indent=2, default=str))


def main():
    client = Anthropic(api_key=os.environ["ANTHROPIC_API_KEY"])

    agent = client.beta.agents.create(
        name="inspect-tokens",
        model="claude-haiku-4-5",
        system="Reply briefly.",
        tools=[{"type": "agent_toolset_20260401"}],
    )
    print(f"agent.id = {agent.id}")

    environment = client.beta.environments.create(
        name="inspect-env",
        config={"type": "cloud", "networking": {"type": "unrestricted"}},
    )
    print(f"environment.id = {environment.id}")

    session = client.beta.sessions.create(
        agent=agent.id,
        environment_id=environment.id,
    )
    print(f"session.id = {session.id}")
    dump("session object at creation", session)

    all_events = []
    with client.beta.sessions.events.stream(session.id) as stream:
        client.beta.sessions.events.send(
            session.id,
            events=[
                {
                    "type": "user.message",
                    "content": [{"type": "text", "text": "Print hello via bash, then stop."}],
                },
            ],
        )
        for event in stream:
            ev_dict = (
                event.model_dump() if hasattr(event, "model_dump") else event
            )
            all_events.append(ev_dict)
            if event.type == "session.status_idle":
                break

    # Re-fetch the session AFTER the run is complete — if any token totals
    # accrue at the session level, they should appear here.
    session_after = client.beta.sessions.retrieve(session.id)
    dump("session object AFTER run completes", session_after)

    # Dump every distinct event type's full payload (one example per type).
    seen_types = {}
    for ev in all_events:
        t = ev.get("type", "<?>") if isinstance(ev, dict) else str(ev)
        if t not in seen_types:
            seen_types[t] = ev
    for t, ev in sorted(seen_types.items()):
        dump(f"event payload [{t}]", ev)

    # Search every event + the session object for any 'token' / 'usage' /
    # 'cost' substring — surfaces hidden usage fields wherever they hide.
    def walk(obj, path="$"):
        if isinstance(obj, dict):
            for k, v in obj.items():
                p = f"{path}.{k}"
                lk = k.lower()
                if any(w in lk for w in ("token", "usage", "cost", "metric")):
                    print(f"  match @ {p}: {json.dumps(v, default=str)[:200]}")
                walk(v, p)
        elif isinstance(obj, list):
            for i, item in enumerate(obj):
                walk(item, f"{path}[{i}]")

    print("\n===== usage/token field hits =====")
    print("\n-- in session-after-run --")
    walk(session_after.model_dump() if hasattr(session_after, "model_dump") else session_after)
    print("\n-- in events --")
    for ev in all_events:
        walk(ev, f"event[{ev.get('type', '?')}]")


if __name__ == "__main__":
    sys.exit(main())
