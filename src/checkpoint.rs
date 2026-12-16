use crate::{cache, config::safe_path, git, locks};
use anyhow::{bail, ensure, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::{collections::HashMap, fs, path::Path, process::Stdio, time::Duration};

pub fn branch(root: &Path, base: &str) -> Result<String> {
    let branch = format!("{base}-checkpoints");
    git::run(root, &["check-ref-format", "--branch", &branch])?;
    ensure!(
        git::run(root, &["symbolic-ref", "--short", "HEAD"])?.trim_ascii() != branch.as_bytes(),
        "checkpoint branch must differ from the base branch"
    );
    Ok(branch)
}

fn fetch(root: &Path, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    if git::run(root, &["ls-remote", "origin", &reference])?.is_empty() {
        return Ok(None);
    }
    git::run(
        root,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+{reference}:refs/l10n/checkpoints"),
        ],
    )?;
    Ok(Some(
        String::from_utf8(git::run(root, &["rev-parse", "refs/l10n/checkpoints"])?)?
            .trim()
            .into(),
    ))
}

fn validate(data: &[u8]) -> Result<Value> {
    let record: Value = serde_json::from_slice(data)?;
    let output = record["output"]
        .as_str()
        .context("checkpoint output must be a string")?;
    let units = record["units"]
        .as_object()
        .context("checkpoint units must be an object")?;
    let key = Regex::new(r"^[0-9a-f]{64}$").unwrap();
    ensure!(
        record["lock"]["output_hash"].as_str() == Some(locks::digest(output).as_str())
            && record["lock"]["hash"].is_string()
            && record["lock"]["output_path"].is_string()
            && units
                .iter()
                .all(|(name, value)| key.is_match(name) && value.is_string()),
        "invalid validated file checkpoint"
    );
    Ok(record)
}

// Keep the published record identities: Python's sorted, ASCII JSON with spaces.
// Changing these bytes would reject old checkpoints or duplicate completed work.
fn legacy_json(value: &Value) -> String {
    match value {
        Value::String(text) => {
            use std::fmt::Write;
            let mut output = String::new();
            for c in serde_json::to_string(text).unwrap().chars() {
                if c as u32 >= 127 {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        write!(output, "\\u{unit:04x}").unwrap();
                    }
                } else {
                    output.push(c);
                }
            }
            output
        }
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(legacy_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!("{}: {}", legacy_json(&json!(key)), legacy_json(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

fn record_key(record: &Value) -> String {
    let mut identity = json!([
        record["lock"]["hash"],
        record["lock"]["output_path"],
        record["output"],
        record["units"]
    ]);
    identity.sort_all_objects();
    locks::digest(legacy_json(&identity))
}

fn contains(root: &Path, head: Option<&str>, path: &str) -> Result<bool> {
    if let Some(head) = head {
        if !git::run(root, &["ls-tree", head, "--", path])?.is_empty() {
            let record = validate(&git::run(root, &["show", &format!("{head}:{path}")])?)?;
            ensure!(
                Some(record_key(&record).as_str())
                    == Path::new(path).file_stem().and_then(|v| v.to_str()),
                "checkpoint record digest mismatch"
            );
            return Ok(true);
        }
    }
    Ok(false)
}

fn addition_ranks(root: &Path, head: &str) -> Result<HashMap<String, usize>> {
    let output = git::run(
        root,
        &[
            "log",
            "-m",
            "--first-parent",
            "--format=%x00COMMIT%x00",
            "--name-only",
            "-z",
            "--diff-filter=A",
            head,
        ],
    )?;
    let mut ranks = HashMap::new();
    let mut rank = 0usize;
    for part in output.split(|&byte| byte == 0) {
        let token = std::str::from_utf8(part)?.trim_start_matches('\n');
        if token == "COMMIT" {
            rank += 1;
        } else if !token.is_empty() {
            ranks.entry(token.to_owned()).or_insert(rank);
        }
    }
    Ok(ranks)
}

pub fn restore(root: &Path, base: &str) -> Result<()> {
    let branch = branch(root, base)?;
    let Some(head) = fetch(root, &branch)? else {
        return Ok(());
    };
    let directory = safe_path(root, ".l10n/cache")?;
    fs::create_dir_all(directory)?;
    let ranks = addition_ranks(root, &head)?;
    let records = git::run(root, &["ls-tree", "-r", "-z", &head])?;
    let pattern = Regex::new(r"^records/[0-9a-f]{64}\.json$").unwrap();
    let mut paths = Vec::new();
    for entry in records.split(|&c| c == 0).filter(|entry| !entry.is_empty()) {
        let separator = entry
            .iter()
            .position(|&c| c == b'\t')
            .context("invalid checkpoint tree entry")?;
        let (metadata, path) = (&entry[..separator], &entry[separator + 1..]);
        let path = std::str::from_utf8(path)?;
        ensure!(
            metadata.starts_with(b"100644 ") && pattern.is_match(path),
            "checkpoint branch contains an unexpected path"
        );
        let rank = ranks.get(path).copied().unwrap_or(usize::MAX);
        paths.push((rank, path.to_owned()));
    }
    // Restore newest checkpoints first so an older record on the append-only
    // branch cannot shadow a later repaired translation for the same unit key.
    paths.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut restored = HashMap::<String, (usize, String)>::new();
    let mut count = 0;
    for (rank, path) in paths {
        let record = validate(&git::run(root, &["show", &format!("{head}:{path}")])?)?;
        ensure!(
            Some(record_key(&record).as_str())
                == Path::new(&path).file_stem().and_then(|v| v.to_str()),
            "checkpoint record digest mismatch"
        );
        let translated_at = record["lock"]["translated_at"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        for (key, value) in record["units"].as_object().unwrap() {
            let unit_path = format!(".l10n/cache/{key}.json");
            let full = safe_path(root, &unit_path)?;
            let write = match restored.get(key) {
                Some((prev_rank, prev_ts)) => {
                    rank == *prev_rank && translated_at.as_str() > prev_ts.as_str()
                }
                None => !full.exists(),
            };
            if write {
                cache::write(root, &unit_path, &serde_json::to_vec(value)?)?;
                restored.insert(key.clone(), (rank, translated_at.clone()));
            }
        }
        count += 1;
    }
    println!("Restored {count} durable file checkpoints");
    Ok(())
}

pub fn publish(root: &Path, branch: &str, record: &Value) -> Result<()> {
    let data = serde_json::to_vec(record)?;
    let record = validate(&data)?;
    let path = format!("records/{}.json", record_key(&record));
    let restored = git::command(root)?
        .args(["rev-parse", "--verify", "refs/l10n/checkpoints"])
        .output()?;
    if restored.status.success()
        && contains(
            root,
            Some(std::str::from_utf8(&restored.stdout)?.trim()),
            &path,
        )?
    {
        return Ok(());
    }
    let blob = String::from_utf8(git::checked(
        git::command(root)?.args(["hash-object", "-w", "--stdin"]),
        Some(&data),
    )?)?
    .trim()
    .to_owned();
    for attempt in 0..5 {
        let head = fetch(root, branch)?;
        if contains(root, head.as_deref(), &path)? {
            return Ok(());
        }
        let temporary = tempfile::tempdir()?;
        let index = temporary.path().join("index");
        let mut command = git::command(root)?;
        command
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_AUTHOR_NAME", "l10n[bot]")
            .env("GIT_AUTHOR_EMAIL", "l10n@users.noreply.github.com")
            .env("GIT_COMMITTER_NAME", "l10n[bot]")
            .env("GIT_COMMITTER_EMAIL", "l10n@users.noreply.github.com");
        git::checked(
            command.args(["read-tree", head.as_deref().unwrap_or("--empty")]),
            None,
        )?;
        let mut update = git::command(root)?;
        git::checked(
            update.env("GIT_INDEX_FILE", &index).args([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{path}"),
            ]),
            None,
        )?;
        let tree = String::from_utf8(git::checked(
            git::command(root)?
                .env("GIT_INDEX_FILE", &index)
                .arg("write-tree"),
            None,
        )?)?
        .trim()
        .to_owned();
        let mut commit = git::command(root)?;
        commit.envs(
            command
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
        commit.args(["commit-tree", &tree]);
        if let Some(head) = &head {
            commit.args(["-p", head]);
        }
        let commit = String::from_utf8(git::checked(
            &mut commit,
            Some(b"chore(l10n): checkpoint validated translations\n"),
        )?)?
        .trim()
        .to_owned();
        let push = git::command(root)?
            .args([
                "push",
                "--quiet",
                "origin",
                &format!("{commit}:refs/heads/{branch}"),
            ])
            .stdin(Stdio::null())
            .output()?;
        if push.status.success() {
            git::run(root, &["update-ref", "refs/l10n/checkpoints", &commit])?;
            return Ok(());
        }
        let current = fetch(root, branch)?;
        if contains(root, current.as_deref(), &path)? {
            return Ok(());
        }
        if current != head {
            continue;
        }
        let (reason, retry) = git::failure(&push);
        ensure!(
            retry && attempt < 4,
            "cannot publish translation checkpoint: {reason}"
        );
        let delay = 1 << attempt;
        eprintln!("Checkpoint push failed: {reason}; retrying in {delay}s");
        std::thread::sleep(Duration::from_secs(delay));
    }
    bail!("checkpoint branch kept changing; retry the translation run")
}
