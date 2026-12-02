#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
target=""
version=""
while (($#)); do
  case "$1" in
    --target) target="${2:?--target needs a value}"; shift 2 ;;
    --version) version="${2:?--version needs a value}"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
done
case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu|x86_64-apple-darwin|aarch64-apple-darwin) ;;
  *) echo 'supply --target with a supported Linux/macOS Rust target triple' >&2; exit 1 ;;
esac
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
  echo 'supply --version X.Y.Z' >&2; exit 1;
}
scripts/build.sh --target "$target" --version "$version"
source_binary=".struo/out/l10n/l10n"
[[ -x "$source_binary" ]] || { echo "missing executable: $source_binary" >&2; exit 1; }
# Native Linux release runners use Ubuntu 22.04; never raise that ABI floor
# accidentally when runners change.
if [[ "$target" == *-linux-gnu ]]; then
  required="$(objdump -T "$source_binary" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -uV | tail -n1)"
  ceiling="2.35"
  highest="$(printf '%s\n%s\n' "${required:-0}" "$ceiling" | sort -V | tail -n1)"
  [[ "$highest" == "$ceiling" ]] || {
    echo "binary requires glibc $required, above release baseline $ceiling" >&2; exit 1;
  }
fi
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
cp "$source_binary" LICENSE NOTICE LICENSE-APACHE "$stage/"
mkdir -p dist
asset="l10n-${version}-${target}.tar.gz"
tar -C "$stage" -czf "dist/$asset" l10n LICENSE NOTICE LICENSE-APACHE
if command -v sha256sum >/dev/null 2>&1; then
  (cd dist && sha256sum "$asset" > "$asset.sha256")
else
  (cd dist && shasum -a 256 "$asset" > "$asset.sha256")
fi
