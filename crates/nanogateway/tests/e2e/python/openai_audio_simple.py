"""OpenAI Chat Completions audio-output client for the e2e harness.

Driven by `python -m _harness.runner openai_audio_simple` from the
otel-exact-match harness in `tests/e2e/otel_exact_match.rs`. The runner
passes the gateway base URL via `NANOGATEWAY_BASE_URL`; the gateway's
builtin `openai` provider routes `/v1/proxy/openai/v1/chat/completions`
to `api.openai.com/v1/chat/completions` with the resolved bearer token.

Mirrors the audio-output example from
https://developers.openai.com/api/docs/guides/audio: a text prompt to the
`gpt-audio-1.5` model with `modalities=["text", "audio"]` and an `audio`
config, which returns the spoken answer under `message.audio` (a base64
WAV plus its `transcript`) with `message.content` left null. We return the
transcript so the runner sees a non-empty body.
"""

from collections.abc import Iterator

from openai import OpenAI

from _harness.interface import TestConfig


class Client:
    DEFAULT_MODEL = "gpt-audio-1.5"
    DEFAULT_PROMPT = "Just say the word 'Hello'"

    def setup(self, cfg: TestConfig) -> None:
        self._cfg = cfg
        self._client = OpenAI(base_url=cfg.base_url, api_key=cfg.api_key)

    def send_request(self, prompt: str) -> str:
        response = self._client.chat.completions.create(
            model=self._cfg.model,
            modalities=["text", "audio"],
            audio={"voice": "alloy", "format": "wav"},
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
        )
        if not response.choices:
            raise RuntimeError("no choices in response")
        message = response.choices[0].message
        # Audio-output responses carry the spoken answer (and its
        # transcript) under `message.audio`; `message.content` is null.
        if message.audio is not None:
            return message.audio.transcript or ""
        return message.content or ""

    def send_streaming(self, prompt: str) -> Iterator[str]:
        # Streaming audio requires a streamable format (`pcm16`); `wav`
        # is non-streamable. The exact-match harness only drives
        # `send_request`, so this path exists to satisfy the protocol.
        stream = self._client.chat.completions.create(
            model=self._cfg.model,
            modalities=["text", "audio"],
            audio={"voice": "alloy", "format": "pcm16"},
            messages=[{"role": "user", "content": prompt}],
            temperature=0.0,
            stream=True,
        )
        for chunk in stream:
            if not chunk.choices:
                continue
            audio = getattr(chunk.choices[0].delta, "audio", None)
            if audio and audio.get("transcript"):
                yield audio["transcript"]
