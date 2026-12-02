#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
trap 'python3 scripts/prepare-graph.py --clear' EXIT
python3 scripts/prepare-graph.py "$@"
struo build l10n
