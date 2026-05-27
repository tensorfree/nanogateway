"""Together Embeddings client for the e2e harness.

Driven by `python -m _harness.runner together_embeddings_simple` from
the otel-exact-match harness in
`tests/e2e/otel_exact_match/embeddings.rs`. The runner passes the
gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's builtin
`together` provider routes `/v1/proxy/together/v1/embeddings` to
`api.together.xyz/v1/embeddings` with the resolved bearer token.

Uses the native `together` SDK (matching the chat-completion test next
door) rather than the OpenAI SDK pointed at Together's OpenAI-compatible
endpoint. The wire shape is the same; this just exercises the path
Together documents for Python consumers.
"""

from together import Together

from _harness.interface import TestConfig


class Client:
    # `intfloat/multilingual-e5-large-instruct` is on Together's
    # serverless tier (the `BAAI/bge-*` family and m2-bert variants
    # require dedicated endpoints — Together returns 400
    # `model_not_available` against the serverless API). Token counts
    # and the echoed response model are deterministic for a given input,
    # which is what the exact-match assertion relies on.
    DEFAULT_MODEL = "intfloat/multilingual-e5-large-instruct"
    DEFAULT_PROMPT = "Hello from the embeddings exact-match test."

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = Together(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.embeddings.create(
            model=self._cfg.model,
            input=prompt,
        )
        if not response.data:
            raise RuntimeError("no data in embeddings response")
        embedding = response.data[0].embedding or []
        return f"embedding[{len(embedding)}]"
