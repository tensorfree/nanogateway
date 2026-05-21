"""Single entrypoint for every Python e2e client.

Spawned by the Rust harness as:

    python -m _harness.runner <client_module>

with cwd set to `tests/e2e/python/` so both `_harness` and the named
client module are importable as top-level packages.

Environment variables (read here, surfaced to the client via TestConfig):

  NANOGATEWAY_BASE_URL   required. The gateway base URL the SDK should
                         hit, including any `/v1/proxy/<provider>/...`
                         suffix the SDK needs.
  NANOGATEWAY_API_KEY    optional, defaults to "fake-nanogateway-key".
                         Real provider key (dynamic cell) or gateway-
                         issued bearer (gateway-auth cell); ignored in
                         builtin.
  NANOGATEWAY_MODEL      optional, defaults to `Client.DEFAULT_MODEL`.
  NANOGATEWAY_PROMPT     optional, defaults to `Client.DEFAULT_PROMPT`.
  NANOGATEWAY_AUTH_MODE  optional, one of 'builtin' | 'dynamic' |
                         'gateway-auth'. Defaults to 'builtin'.
  NANOGATEWAY_STREAM     optional, '1' to drive `send_streaming`, '0'
                         (the default) to drive `send_request`.

Exit codes:

  0   the client returned a non-empty response.
  1   the client raised, or the response was empty.
  2   the harness was misconfigured (missing module arg, missing
      required env var, etc.).
"""

import importlib
import os
import sys

from _harness.interface import TestConfig

_AUTH_MODES = ("builtin", "dynamic", "gateway-auth")


def _die(msg: str, code: int) -> "int":
    print(msg, file=sys.stderr)
    return code


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        return _die(
            f"usage: python -m _harness.runner <client_module>  (got argv={argv!r})",
            2,
        )
    module_name = argv[1]

    base_url = os.environ.get("NANOGATEWAY_BASE_URL")
    if not base_url:
        return _die("NANOGATEWAY_BASE_URL is required", 2)

    auth_mode = os.environ.get("NANOGATEWAY_AUTH_MODE") or "builtin"
    if auth_mode not in _AUTH_MODES:
        return _die(
            f"NANOGATEWAY_AUTH_MODE must be one of {_AUTH_MODES} (got {auth_mode!r})",
            2,
        )

    stream_env = os.environ.get("NANOGATEWAY_STREAM", "0")
    if stream_env not in ("0", "1"):
        return _die(
            f"NANOGATEWAY_STREAM must be '0' or '1' (got {stream_env!r})",
            2,
        )
    stream = stream_env == "1"

    try:
        client_module = importlib.import_module(module_name)
    except ImportError as exc:
        return _die(f"failed to import client module {module_name!r}: {exc}", 2)

    client_cls = getattr(client_module, "Client", None)
    if client_cls is None:
        return _die(f"module {module_name!r} does not expose a `Client` class", 2)

    # Per-Client defaults exist so existing OTEL exact-match tests keep
    # passing without the Rust helper needing to set every env var.
    default_model = getattr(client_cls, "DEFAULT_MODEL", None)
    default_prompt = getattr(client_cls, "DEFAULT_PROMPT", None)

    model = os.environ.get("NANOGATEWAY_MODEL") or default_model
    if not model:
        return _die(
            f"NANOGATEWAY_MODEL is not set and {module_name}.Client has no DEFAULT_MODEL",
            2,
        )
    prompt = os.environ.get("NANOGATEWAY_PROMPT") or default_prompt
    if not prompt:
        return _die(
            f"NANOGATEWAY_PROMPT is not set and {module_name}.Client has no DEFAULT_PROMPT",
            2,
        )
    api_key = os.environ.get("NANOGATEWAY_API_KEY") or "fake-nanogateway-key"

    cfg = TestConfig(
        base_url=base_url,
        api_key=api_key,
        model=model,
        prompt=prompt,
        auth_mode=auth_mode,
    )

    try:
        client = client_cls()
        client.setup(cfg)
        if stream:
            # The matrix helper asserts on the full concatenated stream
            # body (substring contains "Tokyo"), so collapsing chunks
            # here keeps clients free of join-boilerplate. A non-stream-
            # capable client raising AttributeError on `send_streaming`
            # surfaces here as a `client raised` exit 1 — that's the
            # signal to either add a streaming impl or skip the cell.
            chunks = list(client.send_streaming(cfg.prompt))
            response = "".join(chunks)
        else:
            response = client.send_request(cfg.prompt)
    except Exception as exc:
        return _die(f"{module_name} raised: {type(exc).__name__}: {exc}", 1)

    if not response:
        return _die(f"{module_name} returned an empty response", 1)

    print(response)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
