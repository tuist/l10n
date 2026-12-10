use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

pub fn command(root: &Path) -> Result<Command> {
    let mut command = Command::new("git");
    command.arg("--literal-pathspecs").current_dir(root);
    if let Ok(token) = std::env::var("GH_TOKEN") {
        if !token.is_empty() {
            // Override checkout's header without storing credentials in arguments
            // or files. Preserve other inherited Git config entries.
            let count: usize = std::env::var("GIT_CONFIG_COUNT")
                .unwrap_or_else(|_| "0".into())
                .parse()
                .context("invalid Git config count")?;
            let server =
                std::env::var("GITHUB_SERVER_URL").unwrap_or_else(|_| "https://github.com".into());
            let key = format!("http.{server}/.extraheader");
            command
                .env("GIT_CONFIG_COUNT", (count + 2).to_string())
                .env(format!("GIT_CONFIG_KEY_{count}"), &key)
                .env(format!("GIT_CONFIG_VALUE_{count}"), "")
                .env(format!("GIT_CONFIG_KEY_{}", count + 1), key)
                .env(
                    format!("GIT_CONFIG_VALUE_{}", count + 1),
                    format!(
                        "AUTHORIZATION: basic {}",
                        STANDARD.encode(format!("x-access-token:{token}"))
                    ),
                );
        }
    }
    Ok(command)
}

pub fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked(command(root)?.args(args), None)
}

pub fn checked(command: &mut Command, input: Option<&[u8]>) -> Result<Vec<u8>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = if let Some(input) = input {
        let mut child = command.stdin(Stdio::piped()).spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        std::thread::scope(|scope| -> Result<Output> {
            let writer = scope.spawn(move || stdin.write_all(input));
            let output = child.wait_with_output()?;
            let written = writer.join().unwrap();
            if output.status.success() {
                written?;
            }
            Ok(output)
        })?
    } else {
        command.stdin(Stdio::null()).output()?
    };
    if !output.status.success() {
        bail!("Git operation failed: {}", failure(&output).0);
    }
    Ok(output.stdout)
}

pub fn failure(output: &Output) -> (String, bool) {
    // Never log arbitrary remote text or credential-bearing URLs.
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_lowercase();
    if diagnostic.contains("rate limit") || diagnostic.contains("too many requests") {
        return ("remote rate limit".into(), true);
    }
    let status = Regex::new(r"(?:http(?:/\S+)?\s+|returned error:\s*)([45][0-9]{2})\b").unwrap();
    if let Some(captures) = status.captures(&diagnostic) {
        let code: u16 = captures[1].parse().unwrap();
        return (
            format!("HTTP {code}"),
            code == 429 || (500..600).contains(&code),
        );
    }
    for (patterns, reason, retry) in [
        (
            &[
                "authentication failed",
                "permission denied",
                "write access",
                "access denied",
            ][..],
            "authentication or authorization rejected",
            false,
        ),
        (
            &[
                "connection reset",
                "connection timed out",
                "connection closed",
                "remote end hung up",
                "could not resolve host",
            ][..],
            "transport interrupted",
            true,
        ),
        (
            &["cannot lock ref", "failed to update ref"][..],
            "remote ref update contention",
            true,
        ),
        (
            &["pre-receive hook declined", "repository rule"][..],
            "remote policy or hook rejected",
            false,
        ),
    ] {
        if patterns.iter().any(|text| diagnostic.contains(text)) {
            return (reason.into(), retry);
        }
    }
    let curl = Regex::new(r"\brpc failed;\s*curl ([0-9]{1,3})\b").unwrap();
    if let Some(captures) = curl.captures(&diagnostic) {
        let code: u16 = captures[1].parse().unwrap();
        return (
            format!("Git transport error (curl {code})"),
            matches!(code, 5 | 6 | 7 | 16 | 18 | 28 | 52 | 55 | 56 | 92),
        );
    }
    (
        format!(
            "unclassified Git rejection ({}; stdout: {} bytes; stderr: {} bytes)",
            output.status,
            output.stdout.len(),
            output.stderr.len()
        ),
        false,
    )
}
