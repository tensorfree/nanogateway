"""OpenAI Embeddings client for the e2e harness.

Driven by `python -m _harness.runner openai_embeddings_simple` from the
otel-exact-match harness in `tests/e2e/otel_exact_match/embeddings.rs`.
The runner passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the
gateway's builtin `openai` provider routes
`/v1/proxy/openai/v1/embeddings` to `api.openai.com/v1/embeddings` with
the resolved bearer token.

Embeddings is a single-call API with no streaming counterpart, so this
client only implements `send_request`. The runner's `Protocol` is
structural, so omitting `send_streaming` is fine as long as the harness
never sets `NANOGATEWAY_STREAM=1` for embeddings cases (the embeddings
exact-match cases don't).

The "prompt" string is fed in as the embedding `input`, and the
response shape (a vector of floats) is summarized as a string so the
runner's non-empty-response check passes. Determinism on the asserted
fields (`gen_ai.response.model`, `gen_ai.usage.input_tokens`) doesn't
depend on the returned vector — it depends only on the request body —
so we don't compare embeddings or seed any sampling here.
"""

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "text-embedding-3-small"
    DEFAULT_PROMPT = "Hello from the embeddings exact-match test."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.embeddings.create(
            model=self._cfg.model,
            input=prompt,
        )
        if not response.data:
            raise RuntimeError("no data in embeddings response")
        embedding = response.data[0].embedding
        return f"embedding[{len(embedding)}]"
