# Example: TensorZero + OpenAI Python SDK

This example shows how to use the OpenAI Python SDK with the `nanogateway`
LLM gateway to call both OpenAI and Anthropic models through a single SDK.

## Setup

1. Install Python 3.10+.
2. Install the `openai` Python package: `pip install openai` (or `uv add openai`)
3. Set the environment variables `OPENAI_API_KEY` and `ANTHROPIC_API_KEY` in your shell.
4. Start the gateway: `docker compose up` (the gateway will listen on `http://localhost:3000`)
5. In another terminal, run the example: `python main.py` (or `uv run main.py`)

## How It Works

1. The gateway listens on `http://localhost:3000`.
2. `main.py` instantiates the OpenAI SDK. The first path segment of the `base_url` (e.g. `/openai/...`) selects the upstream provider.
3. `main.py` makes a request to the gateway.
4. The gateway injects the appropriate provider credentials from its environment.
5. The gateway proxies the request to the model provider.
