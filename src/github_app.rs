//! GitHub App installation tokens for Git pushes.
//!
//! Installation tokens expire after an hour, and translation runs can take
//! several, so a token minted at the start cannot push the last checkpoint or
//! the final commit. When `L10N_GITHUB_APP_CLIENT_ID` and
//! `L10N_GITHUB_APP_PRIVATE_KEY` are set, every Git command gets a token that
//! is valid for at least `REFRESH_MARGIN`, minted again whenever the cached one
//! is about to expire. Tokens are limited to the current repository and
//! `contents: write`.

use anyhow::{bail, ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use chrono::{DateTime, Duration, Utc};
use ring::{rand::SystemRandom, signature};
use serde::Deserialize;
use std::sync::Mutex;

const REFRESH_MARGIN: Duration = Duration::minutes(10);

static CACHE: Mutex<Option<Token>> = Mutex::new(None);

struct Token {
    token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct AccessToken {
    token: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
}

/// The token Git should authenticate with: a fresh App installation token when
/// App credentials are configured, otherwise `GH_TOKEN`, if set.
pub fn token() -> Result<Option<String>> {
    let client_id = std::env::var("L10N_GITHUB_APP_CLIENT_ID").unwrap_or_default();
    let key = std::env::var("L10N_GITHUB_APP_PRIVATE_KEY").unwrap_or_default();
    match (client_id.is_empty(), key.is_empty()) {
        (true, true) => Ok(std::env::var("GH_TOKEN").ok().filter(|t| !t.is_empty())),
        (false, false) => cached(&mut CACHE.lock().unwrap(), Utc::now(), || {
            mint(&client_id, &key)
        })
        .map(Some),
        _ => {
            bail!("set both L10N_GITHUB_APP_CLIENT_ID and L10N_GITHUB_APP_PRIVATE_KEY, or neither")
        }
    }
}

/// An App installation token, failing unless App credentials are configured,
/// so a caller never pushes with another identity by mistake.
pub fn app_token() -> Result<String> {
    ensure!(
        !std::env::var("L10N_GITHUB_APP_CLIENT_ID")
            .unwrap_or_default()
            .is_empty(),
        "set L10N_GITHUB_APP_CLIENT_ID and L10N_GITHUB_APP_PRIVATE_KEY"
    );
    token()?.context("set L10N_GITHUB_APP_PRIVATE_KEY")
}

fn cached(
    cache: &mut Option<Token>,
    now: DateTime<Utc>,
    mint: impl FnOnce() -> Result<Token>,
) -> Result<String> {
    match cache {
        Some(token) if token.expires_at - now > REFRESH_MARGIN => Ok(token.token.clone()),
        _ => Ok(cache.insert(mint()?).token.clone()),
    }
}

fn mint(client_id: &str, pem: &str) -> Result<Token> {
    let repository = std::env::var("GITHUB_REPOSITORY")
        .context("set GITHUB_REPOSITORY to mint a GitHub App token")?;
    let (_, name) = repository
        .split_once('/')
        .context("GITHUB_REPOSITORY must be owner/name")?;
    let api = std::env::var("GITHUB_API_URL").unwrap_or_else(|_| "https://api.github.com".into());
    let api = api.trim_end_matches('/');
    let jwt = jwt(client_id, pem, Utc::now())?;
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let request = |builder: reqwest::blocking::RequestBuilder| {
        builder
            .bearer_auth(&jwt)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "l10n")
    };
    // Never surface response bodies: report the status only.
    let response = request(client.get(format!("{api}/repos/{repository}/installation")))
        .send()
        .context("could not reach GitHub to find the App installation")?;
    ensure!(
        response.status().is_success(),
        "GitHub App installation lookup returned HTTP {}; install the App on {repository}",
        response.status().as_u16()
    );
    let installation: Installation = response
        .json()
        .context("unexpected installation response")?;
    let response = request(client.post(format!(
        "{api}/app/installations/{}/access_tokens",
        installation.id
    )))
    .json(&serde_json::json!({
        "repositories": [name],
        "permissions": {"contents": "write"},
    }))
    .send()
    .context("could not reach GitHub to mint an App token")?;
    ensure!(
        response.status().is_success(),
        "GitHub App token request returned HTTP {}",
        response.status().as_u16()
    );
    let minted: AccessToken = response.json().context("unexpected App token response")?;
    let expires_at = DateTime::parse_from_rfc3339(&minted.expires_at)
        .context("unexpected App token expiry")?
        .with_timezone(&Utc);
    Ok(Token {
        token: minted.token,
        expires_at,
    })
}

fn jwt(client_id: &str, pem: &str, now: DateTime<Utc>) -> Result<String> {
    let key = private_key(pem)?;
    // Backdate for clock skew; GitHub accepts at most ten minutes of validity.
    let claims = serde_json::json!({
        "iat": (now - Duration::seconds(60)).timestamp(),
        "exp": (now + Duration::minutes(9)).timestamp(),
        "iss": client_id,
    });
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?)
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &signature::RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| anyhow::anyhow!("could not sign the GitHub App JWT"))?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// Accepts GitHub's PKCS#1 keys and PKCS#8 conversions of them.
fn private_key(pem: &str) -> Result<signature::RsaKeyPair> {
    let pem = pem.trim();
    let label = pem
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("-----BEGIN "))
        .and_then(|line| line.strip_suffix("-----"))
        .context("L10N_GITHUB_APP_PRIVATE_KEY is not a PEM private key")?;
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = STANDARD
        .decode(body.trim())
        .context("L10N_GITHUB_APP_PRIVATE_KEY is not valid PEM")?;
    let key = match label {
        "RSA PRIVATE KEY" => signature::RsaKeyPair::from_der(&der),
        "PRIVATE KEY" => signature::RsaKeyPair::from_pkcs8(&der),
        _ => bail!("L10N_GITHUB_APP_PRIVATE_KEY must be an RSA private key"),
    };
    key.map_err(|_| anyhow::anyhow!("L10N_GITHUB_APP_PRIVATE_KEY is not a usable RSA key"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn openssl(args: &[&str], dir: &std::path::Path) {
        let status = Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "openssl {args:?} failed");
    }

    #[test]
    fn signs_jwts_that_verify_with_the_public_key_in_both_pem_formats() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        openssl(&["genrsa", "-out", "generated.pem", "2048"], path);
        openssl(
            &[
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                "generated.pem",
                "-out",
                "pkcs8.pem",
            ],
            path,
        );
        openssl(
            &[
                "rsa",
                "-in",
                "generated.pem",
                "-pubout",
                "-out",
                "public.pem",
            ],
            path,
        );
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        for name in ["generated.pem", "pkcs8.pem"] {
            let pem = std::fs::read_to_string(path.join(name)).unwrap();
            let token = jwt("Iv23client", &pem, now).unwrap();
            let parts: Vec<_> = token.split('.').collect();
            assert_eq!(parts.len(), 3);
            let claims: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
            assert_eq!(claims["iss"], "Iv23client");
            assert_eq!(claims["iat"], 1_800_000_000 - 60);
            assert_eq!(claims["exp"], 1_800_000_000 + 540);
            // Verify with openssl, independently of ring.
            std::fs::write(path.join("message"), format!("{}.{}", parts[0], parts[1])).unwrap();
            std::fs::write(
                path.join("signature"),
                URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            )
            .unwrap();
            openssl(
                &[
                    "dgst",
                    "-sha256",
                    "-verify",
                    "public.pem",
                    "-signature",
                    "signature",
                    "message",
                ],
                path,
            );
        }
    }

    #[test]
    fn reuses_a_token_until_it_is_about_to_expire() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let token = |name: &str, minutes| Token {
            token: name.into(),
            expires_at: now + Duration::minutes(minutes),
        };
        let mut cache = None;
        assert_eq!(
            cached(&mut cache, now, || Ok(token("first", 60))).unwrap(),
            "first"
        );
        // 50 minutes left: reuse without minting.
        let later = now + Duration::minutes(10);
        assert_eq!(
            cached(&mut cache, later, || panic!("minted too early")).unwrap(),
            "first"
        );
        // 9 minutes left, inside the margin: mint again.
        let late = now + Duration::minutes(51);
        assert_eq!(
            cached(&mut cache, late, || Ok(token("second", 111))).unwrap(),
            "second"
        );
        // Already expired: mint again; a failed mint keeps no stale token in use.
        let expired = now + Duration::minutes(200);
        assert!(cached(&mut cache, expired, || bail!("offline")).is_err());
    }

    #[test]
    fn rejects_non_rsa_and_malformed_keys() {
        // Built at runtime so secret scanners don't flag the fixture.
        let pem = |label: &str| format!("-----BEGIN {label}-----\nAAAA\n-----END {label}-----");
        assert!(private_key("not a key").is_err());
        assert!(private_key(&pem("EC PRIVATE KEY")).is_err());
        assert!(private_key(&pem("RSA PRIVATE KEY")).is_err());
    }
}
