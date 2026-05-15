#!/usr/bin/env python3
"""Drive a single GCP Vertex `:generateContent` call through the gateway.

Invoked as a subprocess by the otel-exact-match e2e harness in
`tests/e2e/otel_exact_match.rs`. The gateway resolves GCP application
default credentials itself (provider `credential = { type = "gcp" }` in
`nanogateway-config/builtin/defaults.toml`), so this script just hits the
gateway over plain HTTP. Reads:

  - GATEWAY_BASE_URL: the gateway base URL with the `/gcp_vertex` suffix.
  - GCP_PROJECT, GCP_REGION, GCP_MODEL: drive the Vertex URL path.

Exits non-zero on any HTTP error or empty response so the harness fails loudly.
"""

import json
import os
import sys
import urllib.error
import urllib.request


def main() -> int:
    base = os.environ["GATEWAY_BASE_URL"]
    project = os.environ["GCP_PROJECT"]
    region = os.environ["GCP_REGION"]
    model = os.environ["GCP_MODEL"]
    url = (
        f"{base}/v1/projects/{project}/locations/{region}"
        f"/publishers/google/models/{model}:generateContent"
    )
    body = json.dumps(
        {
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "Output 'Hello'"}],
                }
            ],
            "generationConfig": {
                "temperature": 0.0,
                "maxOutputTokens": 64,
                "thinkingConfig": {"thinkingBudget": 0},
            },
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=body,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req) as resp:
            payload = json.loads(resp.read())
    except urllib.error.HTTPError as e:
        print(f"HTTP {e.code} from gateway: {e.read().decode('utf-8', 'replace')}", file=sys.stderr)
        return 1
    if not payload.get("candidates"):
        print(f"no candidates in response: {payload}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
