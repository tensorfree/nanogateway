"""Shared Protocol every Python e2e client implements.

The Rust harness in `crates/nanogateway/tests/e2e/otel_exact_match.rs`
spawns `python -m _harness.runner <client_module>` for each provider.
The runner constructs a `TestConfig` from environment variables, then
drives the named client through its `GatewayClientTest` methods.

A new provider = a new module exposing `class Client:` that satisfies
this Protocol structurally. No Rust changes are required to add one.
"""

from dataclasses import dataclass
from typing import Protocol


@dataclass(frozen=True)
class TestConfig:
    base_url: str
    api_key: str
    model: str
    prompt: str


class GatewayClientTest(Protocol):
    def setup(self, cfg: TestConfig) -> None: ...
    def send_request(self, prompt: str) -> str: ...
