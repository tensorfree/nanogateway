#!/usr/bin/env python3
"""Drive a single Baseten Chat Completions request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - BASETEN_BASE_URL: the gateway base URL with the
    `/v1/proxy/baseten/v1` suffix (the OpenAI SDK appends
    `/chat/completions` itself).

Baseten's Model APIs (https://docs.baseten.co/quickstart) speak the
OpenAI chat-completions wire format, so the `openai` Python SDK works
unchanged — we just point it at the gateway.

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from openai import OpenAI


def main() -> int:
    client = OpenAI(
        base_url=os.environ["BASETEN_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    response = client.chat.completions.create(
        model="moonshotai/Kimi-K2.6",
        messages=[{"role": "user", "content": "Please respond with only the word 'Hello'."}],
        temperature=0.0,
        max_tokens=64,
    )
    if not response.choices:
        print("no choices in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
