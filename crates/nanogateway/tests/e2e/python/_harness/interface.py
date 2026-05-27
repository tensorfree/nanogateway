"""Shared Protocol every Python e2e client implements.

The Rust harness (e.g. `crates/nanogateway/tests/e2e/otel_exact_match.rs`
and the SDK matrix helper landing alongside the rest of #248) spawns
`python -m _harness.runner <client_module>` for each provider. The
runner constructs a `TestConfig` from environment variables, then drives
the named client through its `GatewayClientTest` methods.

A new provider = a new module exposing `class Client:` that satisfies
this Protocol structurally. No Rust changes are required to add one.
"""

from collections.abc import Iterator
from dataclasses import dataclass
from typing import Protocol


@dataclass(frozen=True)
class TestConfig:
    """Per-call configuration handed to `Client.setup`.

    `auth_mode` tells the client which credential lane the gateway is
    running in for this cell, so SDKs that need to differ between
    "send a real provider key" and "send a gateway-issued bearer" can
    branch on it:

    - `'builtin'`: the gateway resolves credentials itself from its
      env (`OPENAI_API_KEY`, ADC, etc.). `api_key` is a placeholder the
      gateway ignores.
    - `'dynamic'`: the operator wired the provider with a `dynamic::`
      credential source. `api_key` is the real provider secret; clients
      forward it in a `nanogateway-dynamic-api_key` inbound header,
      which the gateway substitutes into the configured upstream
      credential header (e.g., `Authorization: Bearer ...` for OpenAI,
      `x-api-key: ...` for Anthropic).
    - `'gateway-auth'`: gateway has `auth.required = true`. `api_key`
      is a gateway-issued bearer provisioned via `POST /v1/api_keys`.
    """

    base_url: str
    api_key: str
    model: str
    prompt: str
    auth_mode: str


class GatewayClientTest(Protocol):
    """The client contract. Each provider's SDK is wrapped to satisfy
    this. `send_streaming` returns an iterator of incremental text
    chunks (concatenating them is what the runner asserts against);
    `send_request` returns the whole text at once.
    """

    def setup(self, cfg: TestConfig) -> None: ...
    def send_request(self, prompt: str) -> str: ...
    def send_streaming(self, prompt: str) -> Iterator[str]: ...
