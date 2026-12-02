# l10n

Translate repository content and open a pull request with the changes. Supports Markdown, JSON, YAML, gettext, Apple strings, and Android XML.

## 📦 Install

With [mise](https://mise.jdx.dev):

```sh
mise use -g github:tuist/l10n@latest
```

## ⚙️ Configure

Run `l10n init` to create `L10N.md`, then choose your source files and languages:

```yaml
---
source_language: en
model: gpt-4.1
sources:
  "docs/**/*.md": "i18n/{locale}/{relpath}"
targets: [de, es]
---

Describe your product, audience, and terminology here.
```

To translate from your terminal, set `L10N_API_KEY` in your environment and run:

```sh
l10n plan
l10n translate
```

Completion requests have a ten-minute deadline. Set `L10N_REQUEST_TIMEOUT_SECONDS` to a positive integer to override it, including in your workflow's `env`.

For providers that support strict JSON-schema array responses, set `L10N_STRUCTURED_OUTPUT=true` to require exactly one result per input unit. This is opt-in; existing translation memory remains reusable and l10n still validates the response.

Commit the translations and `.10n/` locks. l10n skips unchanged inputs and protects manual translation edits. Ignore `.l10n/` in Git; it holds the local cache and run report.

## 🤖 GitHub Actions

Add `L10N_API_KEY` to your repository secrets and save this as `.github/workflows/translate.yml`:

```yaml
name: Translations
on:
  push:
    branches: [main]

permissions:
  contents: write
  pull-requests: write

concurrency:
  group: translations
  cancel-in-progress: false

jobs:
  translate:
    runs-on: ubuntu-22.04
    steps:
      - uses: actions/checkout@v7
      - uses: tuist/l10n@main
        with:
          api-key: ${{ secrets.L10N_API_KEY }}
          cache: 'false'
```

Enable **Allow GitHub Actions to create and approve pull requests** in your repository's Actions settings. The action creates or updates one PR when translations change. Pin the action to a release commit for reproducible runs. Pass a GitHub App token through `token` if the translation PR needs to trigger other workflows.

The action saves validated translation pieces in GitHub Actions cache, including after a failed translation run. Later runs reuse unchanged pieces; changing the configured provider, model, language, or guidance gives them new cache keys. This also works with `cache: 'false'`, which disables only the optional Struo remote cache.
