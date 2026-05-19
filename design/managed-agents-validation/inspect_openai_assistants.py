#!/usr/bin/env python3
"""OpenAI Assistants v2 equivalent of inspect_managed_agents.py.

Run a minimal Assistants run with a code-interpreter or just-text task,
dump every event payload from the SSE stream, fetch the run / thread /
messages after the run completes, and search for any usage/token
fields anywhere in those payloads.
"""

import json
import os
import sys
import warnings

# Assistants v2 is deprecated; silence the DeprecationWarning so the
# diagnostic output isn't drowned in SDK noise.
warnings.filterwarnings("ignore", category=DeprecationWarning)

from openai import OpenAI


def dump(label, obj):
    print(f"\n===== {label} =====")
    if hasattr(obj, "model_dump"):
        print(json.dumps(obj.model_dump(), indent=2, default=str))
    else:
        print(json.dumps(obj, indent=2, default=str))


def main():
    client = OpenAI(api_key=os.environ["OPENAI_API_KEY"])

    assistant = client.beta.assistants.create(
        name="inspect-tokens-assistants",
        model="gpt-4o-mini",
        instructions="Reply briefly.",
    )
    print(f"# assistant.id = {assistant.id}")

    thread = client.beta.threads.create()
    print(f"# thread.id    = {thread.id}")

    msg = client.beta.threads.messages.create(
        thread_id=thread.id,
        role="user",
        content="Compute 7 * 6 in your head and tell me the answer in one sentence.",
    )
    print(f"# user msg.id  = {msg.id}")
    print()

    all_events = []
    final_run = None
    with client.beta.threads.runs.stream(
        thread_id=thread.id,
        assistant_id=assistant.id,
    ) as stream:
        for event in stream:
            d = event.model_dump() if hasattr(event, "model_dump") else event
            all_events.append(d)
            ev_type = d.get("event") if isinstance(d, dict) else None
            ev_type = ev_type or type(event).__name__
            print(f"### event {len(all_events):02d}: {ev_type}")
            print(json.dumps(d, indent=2, default=str))
            print()
            if ev_type == "thread.run.completed":
                final_run = d.get("data") if isinstance(d, dict) else None

    print(f"# total events: {len(all_events)}")
    print()

    # Re-fetch the run, thread, and messages — anywhere usage might be
    # surfaced after the fact.
    run_after = None
    if final_run and isinstance(final_run, dict) and "id" in final_run:
        run_after = client.beta.threads.runs.retrieve(
            run_id=final_run["id"],
            thread_id=thread.id,
        )
        dump("run object AFTER completion", run_after)

    messages = list(client.beta.threads.messages.list(thread_id=thread.id))
    for i, m in enumerate(messages):
        dump(f"thread.messages[{i}] after completion", m)

    run_steps = (
        list(
            client.beta.threads.runs.steps.list(
                thread_id=thread.id, run_id=final_run["id"]
            )
        )
        if final_run and isinstance(final_run, dict) and "id" in final_run
        else []
    )
    for i, s in enumerate(run_steps):
        dump(f"run.steps[{i}]", s)

    # Recursive search for usage/token fields anywhere.
    def walk(obj, path="$"):
        if isinstance(obj, dict):
            for k, v in obj.items():
                p = f"{path}.{k}"
                lk = str(k).lower()
                if any(w in lk for w in ("token", "usage", "cost", "metric")):
                    print(f"  match @ {p}: {json.dumps(v, default=str)[:200]}")
                walk(v, p)
        elif isinstance(obj, list):
            for i, item in enumerate(obj):
                walk(item, f"{path}[{i}]")

    print("\n===== usage/token field hits =====")
    print("\n-- in events --")
    for ev in all_events:
        ev_type = ev.get("event") if isinstance(ev, dict) else None
        walk(ev, f"event[{ev_type or '?'}]")
    if run_after is not None:
        print("\n-- in run-after --")
        walk(run_after.model_dump() if hasattr(run_after, "model_dump") else run_after)
    print("\n-- in run.steps --")
    for i, s in enumerate(run_steps):
        walk(s.model_dump() if hasattr(s, "model_dump") else s, f"step[{i}]")

    # Cleanup
    try:
        client.beta.assistants.delete(assistant.id)
    except Exception:
        pass


if __name__ == "__main__":
    sys.exit(main())
