#!/usr/bin/env bash
# Sourced by detection/notes; callers run from the repository root.
latest_version="$(git tag -l --sort=version:refname | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | tail -n1 || true)"
older_tags="$(git tag -l | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | grep -vxF "$latest_version" | paste -sd '|' - || true)"
cliff() {
  if [[ -n "$latest_version" ]]; then
    # Bind git-cliff's previous release to the same tag as the commit range.
    # Its timestamp ordering otherwise picks the wrong tag when dates tie.
    git cliff --config cliff.toml --repository . \
      --ignore-tags "^(${older_tags//./\\.})$" "$@" -- "${latest_version}..HEAD"
  else
    git cliff --config cliff.toml --repository . "$@"
  fi
}
