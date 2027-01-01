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

Use `l10n translate --jobs 4` (or `jobs: '4'` in the action) to translate up to four files concurrently. The default is one; choose a limit your provider can handle. Validation and durable checkpoint publication stay serialized, and completed files remain reusable after cancellation or failure.

For providers that support strict JSON-schema array responses, set `L10N_STRUCTURED_OUTPUT=true` to require exactly one result per input unit. This is opt-in; existing translation memory remains reusable and l10n still validates the response.

In structured mode, l10n sends gettext messages with context and asks for one string per target plural form. It builds the catalog locally, keeping message IDs, comments and references from the source. The existing target's plural rule takes precedence over the locale default. If neither is available and the catalog has plurals, l10n requests full PO entries as in unstructured mode.

Commit the translations and `.10n/` locks. l10n skips unchanged inputs and protects manual translation edits. It rejects a translation that adds HTML tags or template syntax its source lacks. Ignore `.l10n/` in Git; it holds the local cache and run report.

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
  cancel-in-progress: true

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

Enable **Allow GitHub Actions to create and approve pull requests** in your repository's Actions settings. The action creates or updates one PR when translations change. Pin the action to a release commit for reproducible runs. Pass a GitHub App token through `token` if the translation PR needs to trigger other workflows. When you pass `github-app-client-id` and `github-app-private-key`, the App pushes the PR branch and the checkpoint branch (`<branch>-checkpoints`), so a ruleset can let only the App write either one. `token` still opens the PR, so the App needs only **Contents: read and write**. Its pushes trigger the PR's checks.

To skip the pull request and commit translations straight to the checked-out branch, set `push: 'true'`. The action commits only translation outputs and `.10n/` locks. If the branch moved during the run, it rebases and retries the push, and it fails on a conflict, because the next run translates from the newer commit. The pushing credentials must be allowed past a protected branch's rules. Use a GitHub App with only **Contents: read and write**, installed on the repository and added to the branch ruleset's bypass list, and pass its `github-app-client-id` and `github-app-private-key`. Installation tokens expire after an hour and runs can take longer, so l10n mints a fresh token, scoped to the repository and `contents: write`, before every checkpoint and translation push. Set `commit-author` to the App's bot, such as `my-app[bot] <1234+my-app[bot]@users.noreply.github.com>`, so Git history tells its commits from those of `GITHUB_TOKEN`. Keep the private key in a deployment environment limited to the default branch, since every branch's workflows can read repository secrets. An App push starts the workflow again, and that run finds nothing to translate. Retired sources delete their translations on the branch too, so review renames before relying on this mode.

The action checkpoints each validated translation, lock, and translation memory on `l10n/translations-checkpoints` (or `<branch>-checkpoints` for a custom branch). New commits can cancel older runs without losing completed files. The next run restores and revalidates that memory; only unfinished or changed work needs inference. Do not edit or delete the checkpoint branch manually.

Recovery runs in the Rust CLI: `l10n recover`, `l10n checkpoint restore`, and `l10n translate --checkpoint-branch l10n/translations`. The action handles installation, GitHub caches, and the PR. Keep the action and CLI version on the same release.

GitHub Actions cache also speeds up restores. Any job of a default branch run can save that cache, and restoring an archive can write any file on the runner, so set `cache-mode: none` on a job that holds an App key; the checkpoint branch then provides the memory. Both persistence mechanisms work with `cache: 'false'`, which disables only the optional Struo remote cache. Changing the provider, model, language, or guidance gives translation pieces new cache keys.
