"""GCP Vertex `generateContent` client for the e2e harness.

Driven by `python -m _harness.runner gcp_vertex_generate_simple` from
the otel-exact-match harness. The runner passes the gateway base URL
via `NANOGATEWAY_BASE_URL` and the model id via `NANOGATEWAY_MODEL`;
the region is read directly from `GCP_VERTEX_REGION` (set per-test by
the Rust harness so a single Client covers both the `global`
shortcut and real regions like `us-central1`).

The project id is *not* read from `GOOGLE_CLOUD_PROJECT` — the test
harness intentionally doesn't thread it through. Instead the client
discovers it via `google.auth.default()`, which walks the same ADC
chain the rest of `google-genai` uses (ADC's quota project, then the
gcloud default config). We have to do this discovery ourselves rather
than lean on the SDK's own resolution because passing
`HttpOptions(base_url=...)` to `genai.Client` short-circuits the SDK's
project/location auto-discovery — it assumes a caller pointing at a
custom URL knows what they want.

Uses the `google-genai` SDK in Vertex mode (`vertexai=True`) rather
than hand-rolled HTTP so the client side of the call matches what real
users write. The SDK still resolves ADC and signs the request with a
bearer token; the gateway strips that and re-signs with its own ADC
token before forwarding upstream.

In the `dynamic` cell (#222), the gateway's `gcp_vertex` provider is
overridden to `type = "bearer", source = "dynamic::vertex_bearer"` —
the gateway no longer resolves ADC itself, so the client computes an
OAuth2 access token from ADC and self-supplies it via the
`nanogateway-dynamic-vertex_bearer` header. The token is short-lived
but the test issues one request per cell so a single refresh suffices.

In the `gateway-auth` cell the gateway runs with `auth.required = true`
and expects a gateway-issued workspace bearer in `Authorization`. We
can't inject that via `HttpOptions(headers=...)` the way the AI Studio
smoke does: in Vertex mode the SDK unconditionally rewrites
`Authorization` to `Bearer <ADC-token>` at request time (see
`_request_once` in `google/genai/_api_client.py`), clobbering any
header we set. Instead we hand the SDK a static bearer credential whose
token *is* the workspace key, so the SDK emits
`Authorization: Bearer <workspace-key>` itself. The gateway's auth
middleware validates it, then re-signs the upstream hop with its own
ADC — exactly like the builtin cell.
"""

import os
from collections.abc import Iterator

import google.auth
import google.auth.transport.requests
from google import genai
from google.genai.types import GenerateContentConfig, HttpOptions, ThinkingConfig
from google.oauth2.credentials import Credentials

from _harness.interface import TestConfig

# `thinking_budget=0` disables reasoning on the Gemini 2.5 / 3 families
# that support it. Without this, the model spends its output budget on
# hidden reasoning tokens before emitting any user-visible text (so a
# tight `max_output_tokens=64` returns zero text parts under
# `finish_reason=length`). Disabling it also drops
# `gen_ai.usage.reasoning.output_tokens` from the OTel span, making the
# asserted span shape match a plain chat completion.
_GENERATE_CONFIG = GenerateContentConfig(
    temperature=0.0,
    max_output_tokens=64,
    thinking_config=ThinkingConfig(thinking_budget=0),
)


class Client:
    DEFAULT_PROMPT = "Please respond with only the word 'Hello'."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        region = os.environ["GCP_VERTEX_REGION"]
        creds, project = google.auth.default(
            scopes=["https://www.googleapis.com/auth/cloud-platform"],
        )
        if project is None:
            raise RuntimeError(
                "ADC did not surface a project id — run "
                "`gcloud auth application-default login` or set "
                "`GOOGLE_CLOUD_PROJECT`/`GOOGLE_CLOUD_QUOTA_PROJECT`"
            )
        headers: dict[str, str] = {}
        # `None` lets the SDK resolve ADC itself (builtin / dynamic
        # upstream); the gateway-auth branch overrides it below.
        sdk_credentials: Credentials | None = None
        if cfg.auth_mode == "dynamic":
            # Gateway is on `dynamic::vertex_bearer` — self-supply an
            # OAuth2 access token from ADC so the gateway can proxy it as
            # `Authorization: Bearer <token>` upstream. `refresh()` is
            # synchronous and only needed once: a single Vertex request
            # well-inside the 1h token lifetime.
            creds.refresh(google.auth.transport.requests.Request())
            headers["nanogateway-dynamic-vertex_bearer"] = creds.token
        elif cfg.auth_mode == "gateway-auth":
            # Static bearer credential carrying the gateway-issued
            # workspace key: the SDK's request-time `Authorization`
            # rewrite (which we can't bypass via headers) then emits
            # `Bearer <workspace-key>` for the auth middleware. See the
            # module docstring for why headers alone don't work.
            sdk_credentials = Credentials(token=cfg.api_key)
        self._client = genai.Client(
            vertexai=True,
            project=project,
            location=region,
            credentials=sdk_credentials,
            http_options=HttpOptions(base_url=cfg.base_url, headers=headers or None),
        )

    def send_request(self, prompt: str) -> str:
        response = self._client.models.generate_content(
            model=self._cfg.model,
            contents=prompt,
            config=_GENERATE_CONFIG,
        )
        if not response.candidates:
            raise RuntimeError(f"no candidates in response: {response}")
        candidate = response.candidates[0]
        if not candidate.content or not candidate.content.parts:
            return ""
        parts = [part.text for part in candidate.content.parts if part.text]
        return "".join(parts)

    def send_streaming(self, prompt: str) -> Iterator[str]:
        # `generate_content_stream` yields partial `GenerateContentResponse`
        # objects in arrival order. Parse `candidates[0].content.parts`
        # directly rather than using the `.text` convenience accessor:
        # `.text` raises `ValueError` when a chunk contains a non-text
        # part (e.g. a function-call delta or a usage-only final chunk),
        # which would surface as a client exception even though the
        # stream itself is fine. Mirrors the defensive shape of
        # `send_request` above.
        stream = self._client.models.generate_content_stream(
            model=self._cfg.model,
            contents=prompt,
            config=_GENERATE_CONFIG,
        )
        for chunk in stream:
            if not chunk.candidates:
                continue
            candidate = chunk.candidates[0]
            if not candidate.content or not candidate.content.parts:
                continue
            for part in candidate.content.parts:
                text = getattr(part, "text", None)
                if text:
                    yield text
