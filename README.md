# l10n

Translate repository content from `L10N.md`, reuse unchanged translations through Struo and Tuist, and maintain a translation pull request after each push to `main`.

The Rust CLI runs without the Glossia service. It follows the repository configuration, context, validation, and incremental translation approach from [glossia/glossia](https://github.com/glossia/glossia), inspected at `ce9af6d21c395a385a6d3c082e72aca99ce95ebc`.

## Local use

Download the archive for your platform from [Releases](https://github.com/tuist/l10n/releases), verify its `.sha256` checksum, and put `l10n` on your `PATH`. Release assets cover Linux and macOS on x86_64 and arm64. Linux requires glibc 2.35 or newer.

```sh
l10n init
l10n plan
export L10N_API_KEY=... # Set this in your shell or secret manager, not L10N.md.
l10n translate
l10n translate --locale de --cache
```

`-C <repository>` works with all commands. `init` refuses to overwrite existing configuration. `plan` prints JSON without contacting a model. `translate` writes validated output and prints a JSON summary; it does not commit or push. The GitHub Action handles PR publication.

Use `L10N_API_KEY` or `OPENAI_API_KEY` for provider authentication. `L10N_API_URL` defaults to `https://api.openai.com/v1` and accepts another HTTPS OpenAI-compatible Chat Completions endpoint. Configure the provider's model identifier in `L10N.md`. Credentials stay out of translation state and cache keys. The CLI refuses redirects and unencrypted non-loopback endpoints.

## Configure translations

```yaml
---
source_language: en
model: gpt-4.1
sources:
  "docs/**/*.md": "i18n/{locale}/docs/{relpath}"
  "messages/en.json": "messages/{locale}.json"
targets:
  de: German
  es: Spanish
frontmatter: preserve
retries: 2
glossary:
  - source: Tuist
    definition: Product name. Keep it untranslated.
---

Write for software developers. Use concise, direct language.
```

Supported configuration:

- `sources`: a pattern-to-output mapping, or a list of patterns with `output` or `target_path`.
- `targets`: a locale list or a locale-to-language-name mapping.
- `source_language`, `model`, `exclude`, `prompt`, `glossary`, `retries`, `frontmatter`, and `validation`.
- `translate`: a list of source rules that override surrounding defaults.
- Nested `L10N.md` files: override settings for their source directory and append context. More specific source rules replace broader rules for the same source and locale.
- `L10N/<locale>.md`: append locale guidance and glossary; optionally override `model` and `validation`.

Output variables are `{locale}` / `{lang}`, `{relpath}`, `{basename}`, and `{ext}`. `{relpath}` starts after the source pattern's non-glob directory prefix. A mapped directory destination appends the source filename; `.pot` outputs become `.po`. Keep output trees outside source globs, or exclude them with `exclude`, to avoid translating translations. Exclusion patterns are relative to the translation rule's directory.

The CLI rejects output collisions, source overwrites, paths outside the repository, and symlink output paths. Commit `.glossia/<source-path>/<locale>.lock` alongside translations, using Glossia's existing lock namespace. Ignore transient files:

```gitignore
.l10n/cache/
.l10n/report.json
.struo/
```

### Formats and validation

Markdown translation preserves source syntax, links, code blocks, inline code, and HTML. The CLI translates Markdown text fragments and leaves raw HTML/MDX attributes unchanged. `frontmatter: preserve` retains YAML or NimblePublisher frontmatter byte-for-byte. `translate` permits YAML string changes but checks keys and non-string values. For NimblePublisher `%{...}` metadata, it translates reader-facing quoted literals such as titles and summaries while retaining slugs, authors, icons, and Elixir syntax; it never evaluates Elixir. JSON and YAML adapters translate string values, preserving keys, array order, and scalar types; they reserialize the document, so comments and original formatting in YAML do not survive.

Gettext PO/POT, Apple `.strings`, Android XML, and plain text have built-in handling. Catalog validation checks stable resource keys, placeholders, nonempty values, and XML structure. Gettext validation checks source IDs, contexts, comments, references, fuzzy flags, and plural counts against the generated `Plural-Forms` header. It does not prove that the model chose the linguistically correct plural formula. Add your native catalog validator when required.

Unknown extensions require a validation command:

```yaml
validation: ["./scripts/validate-translations.sh", "--strict"]
```

The command runs in the repository with the candidate at its real output path. It receives `L10N_SOURCE`, `L10N_OUTPUT`, and `L10N_LOCALE` in the environment. Exit nonzero to reject a candidate. The CLI restores the previous target after each validation attempt and feeds failure feedback into bounded retries. It validates all candidates before applying the translation batch. Validation commands execute repository code: run this workflow on trusted `push` events, not `pull_request_target`.

This port does not include Glossia's hosted accounts, human-review sessions, provider routing, or server-side recovery. Use `validation` argv rather than Glossia agent check commands. Review linguistic quality in the generated PR.

## Tuist cache

Without `--cache`, the CLI keeps translation memory under `.l10n/cache/`. With `--cache`, it also reads and writes through Struo's public action/blob cache interface. Configure the consuming repository's existing `struo.toml` with its own Tuist project:

```toml
[workspace]
include = ["struo.toml"]

[infrastructure.cache]
provider = "tuist"

[infrastructures.tuist]
kind = "tuist"
account = "your-account"
project = "your-project"
```

Create that project in Tuist and authorize your GitHub repository for OIDC, then grant the workflow `id-token: write`. Locally, use `struo auth login --provider tuist`, or supply `TUIST_TOKEN` from your secret manager. The action does not create projects or grant access. Cache failures fail the run; use `cache: 'false'` to opt out rather than silently lose remote caching.

Translation-memory keys include the engine contract, provider URL, model, source path, locale, context, glossary, and unit content. Small JSON/YAML/Markdown edits can reuse unchanged units.

### Translation locks

Like Glossia, the CLI writes a pretty-printed JSON lock per source and locale at `.glossia/<source-path>/<locale>.lock`. Locks contain SHA-256 input fingerprints, a dependency hash tree, the output path and SHA-256 hash, provider/model, translation time, and baseline provenance. The tree tracks source content, resolved context, settings, endpoint, validation argv, and local validator-file contents. `source_commit_sha` records the run's Git HEAD, not per-message history; runs outside Git have `unknown_provenance`. Hosted session IDs and server context are null.

Existing Glossia locks are read in place. The Rust engine has a distinct generation fingerprint because its prompts and extraction differ: switching engines requires one validated translation pass, not a claim that old outputs were generated by this CLI. Corrupt locks fail closed. A target edited since its recorded baseline is preserved while inputs remain unchanged, without advancing that baseline. If inputs also change, the CLI stops for reconciliation rather than overwriting the edit. Retain or explicitly reconcile protected locks before switching engines.

PO/POT fingerprints ignore reference line-number churn and the order/duplication of consecutive reference lines. Locks also carry per-message `po_units`: with unchanged context and catalog headers, unchanged nonempty translations are retained and only changed messages are sent to the provider. Model, context, validator, or header changes invalidate that reuse. The CLI adds a header fingerprint to the unit map; Glossia's legacy unit maps are not treated as compatible Rust-engine baselines.

Source deletion removes unmodified generated outputs and their locks, including when the last source disappears. Removing a locale does not delete old translations. Changed output mappings require explicitly moving or removing the old lock; they never silently abandon an existing baseline.

Source text, guidance, and accepted translations reach your model provider and/or configured cache. Use a Tuist project with appropriate access for sensitive repository content.

## Translate on main and open a PR

Copy [examples/translate.yml](examples/translate.yml) into the consuming repository's `.github/workflows/translate.yml`, add `L10N.md` and the Tuist configuration above, and store the provider key as the Actions secret `L10N_API_KEY`.

The example checks out `main` after each push, downloads checksum-verified l10n and Struo releases, translates changed content, and creates or updates one `l10n/translations` PR. It includes only generated output and changed `.glossia/` locks, not credentials or transient caches. Runs serialize through workflow concurrency. An empty diff creates no PR; a reverted change can close an obsolete PR.

Enable **Allow GitHub Actions to create and approve pull requests** in repository Actions settings. The default `GITHUB_TOKEN` needs `contents: write` and `pull-requests: write`. PRs created with that token do not trigger most downstream workflows; pass a GitHub App token through the action's `token` input if PR CI must run. Keep this automation branch bot-owned; put corrections in the source or translation context, or merge reviewed translation edits together with updated state.

Action inputs include `version` (default `latest`), `struo-version` (default `1.0.0`), `api-url`, `token`, `branch`, and `cache`. `pull-request-url` exposes the resulting PR URL. Pin the action reference and CLI version for reproducible CI once the first l10n release exists.

## Build, test, and release

```sh
mise install
mise run check
mise run build
mise run test
```

Build and test tasks resolve Cargo's locked dependencies, then compile native Struo `cargo_dependencies`, `rust_binary`, and `rust_test` targets. Cargo prepares dependency metadata and vendored sources; Struo owns compilation and caching. The build uses Tuist project `tuist/l10n`, linked to the GitHub repository for OIDC authentication. CI and releases warn and fall back to the local build cache when Tuist is unavailable, following Struo's release policy. Use `STRUO_CACHE_PROVIDER=local mise run build` and the corresponding test command to work without remote caching. Build output: `.struo/out/l10n/l10n`. Run build/test/package helpers sequentially because they generate temporary targets in `struo.toml`.

Pushes to `main`, including merges, run the same git-cliff detection/notes/publication pattern as Struo. Conventional feature, fix, performance, refactor, documentation, style, and test commits can produce releases; chore/CI-only changes do not. The workflow builds four platform archives, checks checksums, and publishes a numeric semantic-version tag at the exact workflow commit. It embeds that version in `l10n --version`. No release PR or version-bump commit is required. Local edits alone do not publish a release.
