#!/usr/bin/env python3
"""Drive a single OpenAI Chat Completions request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - OPENAI_BASE_URL: the gateway base URL with the
    `/v1/proxy/<provider>/v1` suffix (the OpenAI SDK appends
    `/chat/completions` itself).

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from openai import OpenAI


def main() -> int:
    client = OpenAI(
        base_url=os.environ["OPENAI_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    response = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[{"role": "user", "content": "Hello from the exact-match test."}],
        temperature=0.0,
        max_tokens=64,
    )
    if not response.choices:
        print("no choices in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
