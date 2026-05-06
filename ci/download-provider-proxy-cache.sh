#!/bin/bash
set -euxo pipefail
cd $(dirname $0)/${PROVIDER_PROXY_CACHE_DIR:-provider-proxy-cache}
for i in {1..5}; do
  # `--region auto` is required: R2 only accepts a fixed allowlist of region
  # names (wnam | enam | weur | eeur | apac | oc | auto), and the script may
  # be invoked from a workflow that sets AWS_REGION to a real AWS region for
  # live-provider tests.
  if aws s3 --region auto --endpoint-url https://19918a216783f0ac9e052233569aef60.r2.cloudflarestorage.com/ sync --only-show-errors s3://${PROVIDER_PROXY_CACHE_BUCKET} .; then
    break
  else
    echo "Attempt $i failed. Retrying..."
    if [ $i -eq 5 ]; then
      echo "All attempts failed."
      exit 1
    fi
    sleep 5
  fi
done
