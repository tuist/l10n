use anyhow::{ensure, Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

pub fn hash(value: &impl Serialize) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value)?)
        .to_hex()
        .to_string())
}

pub fn write(root: &Path, relative: &str, bytes: &[u8]) -> Result<()> {
    let path = crate::config::safe_path(root, relative)?;
    let parent = path.parent().context("file has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

pub struct Cache<'a> {
    root: &'a Path,
    remote: bool,
}

impl<'a> Cache<'a> {
    pub fn new(root: &'a Path, remote: bool) -> Self {
        Self { root, remote }
    }

    fn command(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut command = Command::new("struo");
        command
            .current_dir(self.root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .context("--cache requires struo on PATH and a configured struo.toml")?;
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input)?;
        }
        let output = child.wait_with_output()?;
        // Provider errors can include authentication details; do not echo stderr.
        ensure!(
            output.status.success(),
            "Struo cache operation failed; check struo auth login and cache configuration"
        );
        Ok(output.stdout)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        let local = crate::config::safe_path(self.root, &format!(".l10n/cache/{key}.json"))?;
        if local.is_file() {
            return Ok(Some(serde_json::from_slice(&fs::read(local)?)?));
        }
        if !self.remote {
            return Ok(None);
        }
        let result: Value = serde_json::from_slice(
            &self.command(&["cache", "action", "get", key, "--format", "json"], None)?,
        )?;
        if result["hit"].as_bool() == Some(false) {
            return Ok(None);
        }
        ensure!(
            result["hit"].as_bool() == Some(true)
                && result["result"]["exit_code"].as_i64() == Some(0),
            "invalid translation cache action"
        );
        let digest = result["result"]["stdout"]
            .as_str()
            .context("cached translation has no blob")?;
        let bytes = self.command(&["cache", "blob", "get", digest], None)?;
        ensure!(
            blake3::hash(&bytes).to_hex().as_str() == digest,
            "cached translation blob digest mismatch"
        );
        let text = serde_json::from_slice(&bytes)?;
        write(self.root, &format!(".l10n/cache/{key}.json"), &bytes)?;
        Ok(Some(text))
    }

    pub fn put(&self, key: &str, text: &str) -> Result<()> {
        let bytes = serde_json::to_vec(text)?;
        if self.remote {
            let result: Value = serde_json::from_slice(&self.command(
                &["cache", "blob", "put", "-", "--format", "json"],
                Some(&bytes),
            )?)?;
            let digest = result["digest"]
                .as_str()
                .context("Struo did not return a blob digest")?;
            self.command(
                &[
                    "cache", "action", "put", key, "--stdout", digest, "--format", "json",
                ],
                None,
            )?;
        }
        write(self.root, &format!(".l10n/cache/{key}.json"), &bytes)
    }
}
