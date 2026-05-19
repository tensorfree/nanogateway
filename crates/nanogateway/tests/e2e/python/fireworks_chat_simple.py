#!/usr/bin/env python3
"""Drive a single Fireworks Chat Completions request through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. Reads:

  - FIREWORKS_BASE_URL: the gateway base URL with the
    `/v1/proxy/fireworks/inference` suffix. When `base_url` is set, the
    Fireworks SDK appends `/v1/chat/completions` (the `inference/` prefix
    is part of the override, not added by the SDK like in the default
    `api.fireworks.ai/inference/v1/chat/completions` URL).

Uses the native `fireworks-ai` SDK (alpha) — `from fireworks import
Fireworks` — rather than the OpenAI SDK pointed at Fireworks'
OpenAI-compatible endpoint, so this test exercises the path Fireworks
documents as the primary one for Python consumers.

Exits non-zero on any SDK / response error so the harness fails loudly.
"""

import os
import sys

from fireworks import Fireworks


def main() -> int:
    client = Fireworks(
        base_url=os.environ["FIREWORKS_BASE_URL"],
        api_key="fake-nanogateway-key",  # The real key is applied by nanogateway
    )
    response = client.chat.completions.create(
        model="accounts/fireworks/models/deepseek-v4-pro",
        messages=[{"role": "user", "content": "Please respond with only the word 'Hello'."}],
        temperature=0.0,
        max_tokens=64,
        # deepseek-v4-pro is a hybrid reasoning model; with thinking enabled
        # the reasoning tokens get counted in `output_tokens` and vary run-to-run
        # even at temperature=0, breaking the otel exact-match assertion.
        thinking={"type": "disabled"},
    )
    if not response.choices:
        print("no choices in response", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
