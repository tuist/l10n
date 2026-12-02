#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
# Match tuist/struo's release policy: prefer Tuist, but do not block builds
# before the project/OIDC trust exists or when the cache service is unavailable.
provider=local
probe=0000000000000000000000000000000000000000000000000000000000000000
if struo auth login --provider tuist --no-browser &&
  STRUO_CACHE_PROVIDER=tuist struo cache action get "$probe" >/dev/null; then
  provider=tuist
else
  echo 'warning: Tuist cache is unavailable; building with the local cache' >&2
fi
echo "STRUO_CACHE_PROVIDER=$provider"
if [[ -n "${GITHUB_ENV:-}" ]]; then
  echo "STRUO_CACHE_PROVIDER=$provider" >> "$GITHUB_ENV"
fi
