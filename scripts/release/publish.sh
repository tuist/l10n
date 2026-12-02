#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
version=""
notes=""
dist=""
while (($#)); do
  case "$1" in
    --version) version="${2:?--version needs a value}"; shift 2 ;;
    --notes) notes="${2:?--notes needs a value}"; shift 2 ;;
    --dist) dist="${2:?--dist needs a value}"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
done
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && -s "$notes" && -d "$dist" ]] || {
  echo 'usage: publish.sh --version X.Y.Z --notes FILE --dist DIRECTORY' >&2; exit 1;
}
# Assert the complete matrix is present before creating the tag/release.
artifacts=()
for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin; do
  archive="$dist/l10n-${version}-${target}.tar.gz"
  [[ -s "$archive" && -s "$archive.sha256" ]] || {
    echo "missing release assets for $target" >&2; exit 1;
  }
  artifacts+=("$archive" "$archive.sha256")
done
gh release create "$version" --repo tuist/l10n --title "$version" \
  --notes-file "$notes" --target "$(git rev-parse HEAD)" "${artifacts[@]}"
