#!/usr/bin/env bash
# Run the gateway locally against the dogfood config (auth + authz + credentials +
# usage). Boots via the meta-config (`dogfood.meta.toml`), which loads the upstream
# provider keys from ~/Development/.env and serves dogfood.toml on 127.0.0.1:8787.
#
#   ./run-local.sh
#
# This script's only job before booting: confirm the provider keys are present, so a
# missing key is a clear message here instead of a confusing 401 from the upstream.
set -euo pipefail
cd "$(dirname "$0")"

ENV_FILE="${HOME}/Development/.env"
META="dogfood.meta.toml"
ADDR="127.0.0.1:8787"

# A key counts as present if it's in the .env the meta will load, OR already exported.
have_key() {
  local k="$1"
  { [ -f "$ENV_FILE" ] && grep -qE "^${k}=" "$ENV_FILE"; } || [ -n "${!k:-}" ]
}

present=() missing=()
for k in ANTHROPIC_API_KEY OPENAI_API_KEY; do
  if have_key "$k"; then present+=("$k"); else missing+=("$k"); fi
done

[ ${#present[@]} -gt 0 ] && echo "✓ provider key(s) found: ${present[*]}"
if [ ${#missing[@]} -gt 0 ]; then
  echo "⚠ missing: ${missing[*]} — add to $ENV_FILE (e.g. ANTHROPIC_API_KEY=sk-ant-…)"
fi
if [ ${#present[@]} -eq 0 ]; then
  echo "✗ no provider keys at all — the gateway would boot but every upstream call 401s. Aborting."
  exit 1
fi

cat <<EOF

▶ booting on http://${ADDR}  (config: dogfood.toml · secrets: ${ENV_FILE})
  try it:
    curl -s http://${ADDR}/v1/proxy/anthropic/v1/messages \\
      -H 'tensorzero-api-key: sk-dev' -H 'anthropic-version: 2023-06-01' \\
      -d '{"model":"claude-haiku-4-5-20251001","max_tokens":16,
           "messages":[{"role":"user","content":"What is the capital of Japan?"}]}'

EOF

exec env SPIKE_META="$META" cargo run --quiet
