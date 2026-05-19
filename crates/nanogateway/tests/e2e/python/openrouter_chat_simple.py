#!/usr/bin/env python3
"""Drive a single OpenRouter Chat Completions request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - OPENROUTER_BASE_URL: the gateway base URL with the
    `/v1/proxy/<provider>/api/v1` suffix (the OpenAI SDK appends
    `/chat/completions` itself, and OpenRouter's chat completions
    endpoint sits under `/api/v1/` rather than `/v1/`).

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from openai import OpenAI


def main() -> int:
    client = OpenAI(
        base_url=os.environ["OPENROUTER_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    # OpenRouter-specific routing extensions passed via the OpenAI SDK's
    # `extra_body` to make the request deterministic:
    #
    # - `provider.order=["OpenAI"]` + `allow_fallbacks=false` pins the
    #   underlying backend to OpenAI. Without this, OpenRouter may serve
    #   the request from Azure (or another OpenAI-compatible host) whose
    #   tokenizer / `usage` reporting differs by ±1 on `output_tokens`
    #   for identical responses at T=0.
    # - `usage.include=true` asks OpenRouter to forward the upstream
    #   `usage` block unmodified.
    response = client.chat.completions.create(
        model="openai/gpt-4o-mini",
        messages=[{"role": "user", "content": "Hello from the exact-match test."}],
        temperature=0.0,
        max_tokens=64,
        extra_body={
            "provider": {"order": ["OpenAI"], "allow_fallbacks": False},
            "usage": {"include": True},
        },
    )
    if not response.choices:
        print("no choices in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
