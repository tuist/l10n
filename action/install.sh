#!/usr/bin/env bash
set -euo pipefail

case "${RUNNER_OS:?}/${RUNNER_ARCH:?}" in
  Linux/X64) target=x86_64-unknown-linux-gnu ;;
  Linux/ARM64) target=aarch64-unknown-linux-gnu ;;
  macOS/X64) target=x86_64-apple-darwin ;;
  macOS/ARM64) target=aarch64-apple-darwin ;;
  *) echo 'l10n supports Linux and macOS x64/arm64 runners' >&2; exit 1 ;;
esac

install_dir="$(mktemp -d "${RUNNER_TEMP:?}/l10n-bin.XXXXXX")"
download_dir="$(mktemp -d "${RUNNER_TEMP}/l10n-download.XXXXXX")"
trap 'rm -rf "$download_dir"' EXIT

install_release() {
  local name="$1" version="$2" archive expected actual
  if [[ "$version" == latest ]]; then
    version="$(gh release view --repo "tuist/$name" --json tagName --jq .tagName)"
  fi
  if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "invalid $name release version" >&2
    exit 1
  fi
  archive="${name}-${version}-${target}.tar.gz"
  gh release download "$version" --repo "tuist/$name" --pattern "$archive" --pattern "$archive.sha256" --dir "$download_dir"
  expected="$(awk 'NR == 1 {print $1}' "$download_dir/$archive.sha256")"
  if command -v sha256sum >/dev/null; then
    actual="$(sha256sum "$download_dir/$archive" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$download_dir/$archive" | awk '{print $1}')"
  fi
  [[ "$actual" == "$expected" ]] || { echo "$name checksum mismatch" >&2; exit 1; }
  # Extract only the expected executable, never arbitrary archive paths.
  tar -xzf "$download_dir/$archive" -C "$install_dir" "$name"
  chmod +x "$install_dir/$name"
  "$install_dir/$name" --version
}

install_release l10n "${L10N_INSTALL_VERSION:?}"
if [[ "${L10N_USE_CACHE:-true}" == true ]]; then
  install_release struo "${STRUO_INSTALL_VERSION:?}"
fi
echo "$install_dir" >> "${GITHUB_PATH:?}"
