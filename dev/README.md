# Local OTel viewer for dev

See what the gateway is actually emitting on the OTel wire, instead of
inferring it from `cargo test`.

Brings up [Arize Phoenix](https://docs.arize.com/phoenix) as a profile-gated
docker-compose service. Phoenix natively renders the `gen_ai.*` semantic
conventions: messages show up as chat threads, tool calls are structured,
prompts and streaming completions are first-class.

## One command (assuming a gateway is already running)

```sh
uv run --project dev dev/demo.py
```

This:

1. Brings up Phoenix on http://localhost:6006 (idempotent).
2. Probes your gateway at `http://localhost:3000` (override with
   `--gateway-url`).
3. Fires a couple of representative SDK requests at whichever providers
   have their API keys set (skips the rest with a printed note).
4. Prints the Phoenix UI URL.

## Full flow from scratch

### 1. Start Phoenix

Either let `demo.py` do it, or directly:

```sh
docker compose --profile dev up -d phoenix
```

Tear it down (and wipe the in-memory traces) with:

```sh
docker compose --profile dev down phoenix
```

### 2. Start the gateway pointed at Phoenix

In a separate terminal:

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:6006/v1/traces \
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf \
OTEL_SERVICE_NAME=nanogateway-dev \
cargo run
```

Built-in providers register only when their API keys are set; export
the ones you want exercised (e.g. `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`)
in this shell.

### 3. Drive sample requests

```sh
uv run --project dev dev/demo.py
```

Or skip Phoenix's startup step if it's already up:

```sh
uv run --project dev dev/demo.py --no-phoenix
```

### 4. View the spans

Open http://localhost:6006 in your browser. Each request shows up as a
trace; click into it to see the `gen_ai.*` attributes, request/response
messages, token usage, and finish reasons rendered as structured fields.

## How traces actually get generated

Phoenix is just a receiver. Traces appear because **the gateway emits
spans for every HTTP request it handles** and exports them via OTLP to
Phoenix. `demo.py` is one way to fire requests — but anything that hits
the gateway works:

```sh
# Bare curl produces a SERVER span (no gen_ai.* content if the route
# doesn't match a parser):
curl http://localhost:3000/anything

# SDK request produces both a SERVER span and an inner CLIENT span
# decorated with `gen_ai.*`:
curl -X POST http://localhost:3000/openai/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}'
```

Point your real app at `http://localhost:3000/<provider>/...` instead
of the provider's direct URL and you'll see all of its traffic show up
in Phoenix.

## What this is not

- **Not the default exporter.** Phoenix is gated behind `--profile dev`
  so `docker compose up` keeps its minimal surface (postgres, valkey).
- **Not a replacement for `cargo test`.** The e2e tests in
  `crates/nanogateway/tests/e2e/otel.rs` are still the source of truth
  for OTel correctness; this viewer is for the "I'm changing a parser
  and want to *see* the output" loop.
- **Not persistent.** Phoenix runs without a volume, so traces are
  wiped when the container restarts. Easier to scrub state between
  iterations.
