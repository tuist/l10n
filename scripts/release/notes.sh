#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
if [[ $# != 2 || "$1" != --version || ! "$2" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo 'usage: notes.sh --version X.Y.Z' >&2
  exit 1
fi
source scripts/release/common.sh
rendered="$(cliff --tag "$2")"
awk '!found && /<!-- RELEASE NOTES START -->/ { found = 1; next } found' <<< "$rendered"
