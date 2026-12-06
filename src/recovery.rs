//! Restore an open translation PR without overwriting newer base-branch edits.
use crate::{config, git, locks};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Command,
};

// Unlike Path::components(), this rejects repeated separators and embedded dots.
fn validate_path(path: &str) -> Result<&str> {
    ensure!(
        !path.is_empty()
            && !path.contains(['\\', '\n', '\r', '\0'])
            && !path.starts_with('/')
            && path
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".." | ".git" | ".struo")),
        "invalid pending translation path"
    );
    Ok(path)
}

fn lock_path(source: &str, locale: &str) -> Result<String> {
    validate_path(source)?;
    let path = locks::path(source, locale);
    validate_path(&path)?;
    Ok(path)
}

fn text(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)
        .context("invalid UTF-8 in pending recovery metadata")?
        .trim()
        .to_owned())
}

fn paths(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let path =
                std::str::from_utf8(p).context("invalid UTF-8 in pending translation path")?;
            Ok(validate_path(path)?.to_owned())
        })
        .collect()
}

fn entry(root: &Path, revision: &str, path: &str) -> Result<Vec<u8>> {
    git::run(root, &["ls-tree", "-z", revision, "--", path])
}

fn regular(entry: &[u8]) -> bool {
    entry.starts_with(b"100644 ") || entry.starts_with(b"100755 ")
}

#[derive(Deserialize)]
struct Ownership {
    source_path: String,
    output_path: String,
}

fn read_ownership(root: &Path, revision: &str, path: &str) -> Result<Ownership> {
    serde_json::from_slice(&git::run(root, &["show", &format!("{revision}:{path}")])?)
        .context("invalid pending translation lock")
}

fn check_lock_path(path: &str, lock: &Ownership) -> Result<()> {
    let locale = Path::new(path)
        .file_stem()
        .and_then(|p| p.to_str())
        .context("invalid translation lock path")?;
    ensure!(
        path == lock_path(&lock.source_path, locale)?,
        "translation lock path mismatch"
    );
    Ok(())
}

fn plan_ownership(plan: &[config::Item]) -> Result<BTreeMap<String, String>> {
    plan.iter()
        .map(|item| {
            validate_path(&item.output)?;
            Ok((lock_path(&item.source, &item.locale)?, item.output.clone()))
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    head_ref_oid: String,
    is_cross_repository: bool,
}

fn restore(root: &Path, branch: &str) -> Result<(Vec<String>, bool)> {
    git::run(root, &["check-ref-format", "--branch", branch])?;
    let base_branch = text(git::run(root, &["symbolic-ref", "--short", "HEAD"])?)?;
    ensure!(
        branch != base_branch,
        "translation branch must differ from the base branch"
    );
    let repository = std::env::var("GITHUB_REPOSITORY")
        .context("set GITHUB_REPOSITORY for pending-PR recovery")?;
    // gh inherits its authentication environment; never surface its raw stderr.
    let response = Command::new("gh")
        .current_dir(root)
        .args([
            "pr",
            "list",
            "--repo",
            &repository,
            "--head",
            branch,
            "--base",
            &base_branch,
            "--state",
            "open",
            "--json",
            "headRefOid,isCrossRepository",
        ])
        .output()
        .context("could not execute GitHub PR query")?;
    ensure!(
        response.status.success(),
        "GitHub PR query failed; check GitHub authentication and repository access"
    );
    let prs: Vec<PullRequest> =
        serde_json::from_slice(&response.stdout).context("invalid GitHub PR query response")?;
    let prs = prs
        .into_iter()
        .filter(|pr| !pr.is_cross_repository)
        .collect::<Vec<_>>();
    if prs.is_empty() {
        return Ok((vec![], false));
    }
    ensure!(prs.len() == 1, "expected one pending translation PR");
    ensure!(
        git::checked(
            git::command(root)?.args(["diff", "--cached", "--quiet"]),
            None
        )
        .is_ok(),
        "pending-PR recovery requires an unstaged index"
    );
    let mut fetch = vec!["fetch", "--no-tags"];
    if text(git::run(root, &["rev-parse", "--is-shallow-repository"])?)? == "true" {
        fetch.push("--unshallow");
    }
    let base_ref = format!("refs/heads/{base_branch}");
    let pending_ref = format!("+refs/heads/{branch}:refs/l10n/pending");
    fetch.extend(["origin", &base_ref, &pending_ref]);
    git::run(root, &fetch)?;
    let pending = text(git::run(root, &["rev-parse", "refs/l10n/pending"])?)?;
    ensure!(
        pending == prs[0].head_ref_oid,
        "pending PR changed during recovery; rerun the workflow"
    );
    let ancestor = text(git::run(root, &["merge-base", "HEAD", &pending])?)?;
    let changed = paths(&git::run(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &ancestor,
            &pending,
        ],
    )?)?;
    if changed.is_empty() {
        return Ok((vec![], false));
    }

    let temporary = tempfile::Builder::new().prefix("l10n-recover-").tempdir()?;
    let checkout = temporary.path().join("base");
    let checkout_arg = checkout
        .to_str()
        .context("invalid recovery worktree path")?;
    git::run(
        root,
        &["worktree", "add", "--detach", checkout_arg, &ancestor],
    )?;
    let result = (|| -> Result<(Vec<String>, bool)> {
        // Only the ancestor's configuration and locks define what this PR owns.
        let mut owned = plan_ownership(&config::plan(&checkout, None)?)?;
        let files = git::run(root, &["ls-tree", "-r", "-z", &ancestor, "--", ".10n"])?;
        for record in files.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let tab = record
                .iter()
                .position(|b| *b == b'\t')
                .context("invalid Git tree entry")?;
            let name =
                std::str::from_utf8(&record[tab + 1..]).context("invalid translation lock path")?;
            if !name.ends_with(".lock") {
                continue;
            }
            validate_path(name)?;
            ensure!(regular(record), "translation locks must be regular files");
            let lock = read_ownership(root, &ancestor, name)?;
            check_lock_path(name, &lock)?;
            validate_path(&lock.output_path)?;
            owned.insert(name.to_owned(), lock.output_path);
        }
        let current_plan = config::plan(root, None)?;
        let current_sources = current_plan
            .iter()
            .map(|p| p.source.as_str())
            .collect::<BTreeSet<_>>();
        let current_locks = plan_ownership(&current_plan)?;
        let current_outputs = current_locks
            .iter()
            .map(|(name, output)| (output, name))
            .collect::<BTreeMap<_, _>>();
        let touched =
            |name: &String, output: &String| changed.contains(name) || changed.contains(output);
        for (name, output) in &owned {
            if !touched(name, output) {
                continue;
            }
            ensure!(
                !current_sources.contains(output.as_str())
                    && current_outputs
                        .get(output)
                        .is_none_or(|owner| *owner == name)
                    && current_locks
                        .get(name)
                        .is_none_or(|target| target == output),
                "current base changed translation ownership: {output}"
            );
        }
        let allowed = owned.keys().chain(owned.values()).collect::<BTreeSet<_>>();
        for path in &changed {
            ensure!(
                allowed.contains(path),
                "pending PR contains a non-translation path: {path}"
            );
            for revision in [&ancestor, &pending] {
                let record = entry(root, revision, path)?;
                ensure!(
                    record.is_empty() || regular(&record),
                    "pending PR contains a non-regular file: {path}"
                );
            }
            // Also reject symlink components in the live checkout before applying.
            config::safe_path(root, path)?;
            if let Some(output) = owned.get(path) {
                if !entry(root, &pending, path)?.is_empty() {
                    let lock = read_ownership(root, &pending, path)?;
                    let locale = Path::new(path)
                        .file_stem()
                        .and_then(|p| p.to_str())
                        .context("invalid translation lock path")?;
                    ensure!(
                        path == &lock_path(&lock.source_path, locale)?
                            && lock.output_path == *output,
                        "pending PR changed lock ownership: {path}"
                    );
                }
            }
        }

        // All conflict-prone operations run against an isolated index/worktree.
        let index = temporary.path().join("index");
        let isolated = |args: &[&str], input: Option<&[u8]>| -> Result<Vec<u8>> {
            git::checked(
                git::command(root)?.args(args).env("GIT_INDEX_FILE", &index),
                input,
            )
        };
        isolated(&["read-tree", "HEAD"], None)?;
        let mut outstanding = Vec::new();
        for path in &changed {
            if entry(root, "HEAD", path)? != entry(root, &pending, path)? {
                outstanding.push(path.as_str());
            }
        }
        if !outstanding.is_empty() {
            let mut args = vec![
                "diff",
                "--binary",
                "--full-index",
                "--no-renames",
                &ancestor,
                &pending,
                "--",
            ];
            args.extend(outstanding);
            let patch = git::run(root, &args)?;
            isolated(&["apply", "--cached", "--3way"], Some(&patch))?;
        }
        let tree = text(isolated(&["write-tree"], None)?)?;
        git::run(&checkout, &["read-tree", "--reset", "-u", &tree])?;
        let prospective = config::plan(&checkout, None)?;
        let sources = prospective
            .iter()
            .map(|p| p.source.as_str())
            .collect::<BTreeSet<_>>();
        for (name, output) in &owned {
            ensure!(
                !touched(name, output) || !sources.contains(output.as_str()),
                "current base changed translation ownership: {output}"
            );
        }
        let merged = git::run(root, &["diff", "--binary", "--full-index", "HEAD", &tree])?;
        let restored = paths(&git::run(
            root,
            &["diff", "--name-only", "--no-renames", "-z", "HEAD", &tree],
        )?)?;
        if !merged.is_empty() {
            git::checked(
                git::command(root)?.args(["apply", "--index", "--check"]),
                Some(&merged),
            )?;
            // Keep real-index deletions unstaged for the publisher's git add.
            git::checked(git::command(root)?.arg("apply"), Some(&merged))?;
        }
        let lock_directory = config::safe_path(root, ".10n")?;
        let mut has_locks = false;
        if lock_directory.exists() {
            for entry in ignore::WalkBuilder::new(&lock_directory)
                .standard_filters(false)
                .build()
            {
                let entry = entry?;
                if entry.path().extension().is_some_and(|ext| ext == "lock") {
                    has_locks = true;
                    break;
                }
            }
        }
        let retired_all =
            current_plan.is_empty() && !has_locks && changed.iter().all(|p| !root.join(p).exists());
        Ok((restored, retired_all))
    })();
    let cleanup = git::run(root, &["worktree", "remove", "--force", checkout_arg]);
    let recovered = result?;
    cleanup?;
    Ok(recovered)
}

pub fn recover(root: &Path, branch: &str) -> Result<()> {
    let (paths, retired_all) = restore(root, branch)?;
    crate::cache::write(
        root,
        ".l10n/pending.json",
        format!(
            "{}\n",
            serde_json::json!({"paths": paths, "retired_all": retired_all})
        )
        .as_bytes(),
    )?;
    println!("Recovered {} pending translation paths", paths.len());
    Ok(())
}
