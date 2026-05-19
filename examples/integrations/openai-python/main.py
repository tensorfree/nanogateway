from openai import OpenAI

gateway_url = "http://localhost:3000"  # via `docker-compose.yml`

# OpenAI (transparent proxy)
openai_client = OpenAI(base_url=f"{gateway_url}/v1/proxy/openai/v1")
openai_response = openai_client.chat.completions.create(
    model="gpt-5-mini",
    messages=[{"role": "user", "content": "What is the capital of Japan?"}],
)
print("OpenAI:", openai_response.choices[0].message.content)

# Anthropic (transparent proxy)
anthropic_client = OpenAI(base_url=f"{gateway_url}/v1/proxy/anthropic/v1")
anthropic_response = anthropic_client.chat.completions.create(
    model="claude-haiku-4-5",
    messages=[{"role": "user", "content": "What is the capital of Japan?"}],
)
print("Anthropic:", anthropic_response.choices[0].message.content)

# TODO: add an example that uses the unified endpoint
