use crate::config::{safe_path, Item};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

pub const ENGINE_VERSION: u32 = 1;

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

fn fingerprint(mut value: Value) -> String {
    value.sort_all_objects();
    digest(serde_json::to_vec(&value).unwrap())
}

fn node(kind: &str, label: &str, metadata: Value, children: Vec<Value>) -> Value {
    let hashes = children.iter().map(|v| &v["hash"]).collect::<Vec<_>>();
    let hash =
        fingerprint(json!({"kind":kind,"label":label,"metadata":metadata,"child_hashes":hashes}));
    json!({"kind":kind,"label":label,"metadata":metadata,"children":children,"hash":hash})
}

pub fn path(source: &str, locale: &str) -> String {
    format!(".glossia/{source}/{locale}.lock")
}

// Keep Glossia's format and namespace so an existing repo can move between runners.
// Unknown fields survive reads; new engine fingerprints deliberately invalidate old inputs.
#[derive(Clone, Serialize, Deserialize)]
pub struct Lock {
    pub hash: String,
    pub source_path: String,
    pub output_path: String,
    pub output_hash: String,
    #[serde(default)]
    pub hash_tree: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub po_units: Option<BTreeMap<String, String>>,
    #[serde(flatten)]
    pub metadata: BTreeMap<String, Value>,
}

impl Lock {
    pub fn read(root: &Path, source: &str, locale: &str) -> Result<Option<Self>> {
        let path = safe_path(root, &path(source, locale))?;
        if !path.exists() {
            return Ok(None);
        }
        let lock: Self = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("invalid translation lock {}", path.display()))?;
        ensure!(
            lock.source_path == source,
            "translation lock source mismatch"
        );
        Ok(Some(lock))
    }

    pub fn context_matches(&self, tree: &Value) -> bool {
        match (
            self.hash_tree["root"]["children"].as_array(),
            tree["root"]["children"].as_array(),
        ) {
            (Some(old), Some(new)) if old.len() > 1 && new.len() > 1 => old[1..] == new[1..],
            _ => false,
        }
    }

    pub fn new(item: &Item, tree: Value, output: &str, source: &str, root: &Path) -> Result<Self> {
        let commit = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        let metadata = BTreeMap::from([
            ("provider".into(), json!("openai-compatible")),
            ("model".into(), json!(item.model)),
            (
                "translated_at".into(),
                json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            ),
            ("server_context".into(), Value::Null),
            ("baseline_schema_version".into(), json!(1)),
            (
                "protection_state".into(),
                json!(if commit.is_some() {
                    "recorded"
                } else {
                    "unknown_provenance"
                }),
            ),
            ("source_commit_sha".into(), json!(commit)),
            ("translation_session_id".into(), Value::Null),
        ]);
        Ok(Self {
            hash: tree["root"]["hash"].as_str().unwrap().into(),
            source_path: item.source.clone(),
            output_path: item.output.clone(),
            output_hash: digest(output),
            hash_tree: tree,
            po_units: if is_po(&item.source) {
                Some(po_units(source)?)
            } else {
                None
            },
            metadata,
        })
    }
}

pub fn tree(item: &Item, source: &str, endpoint: &str, validators: &[String]) -> Value {
    let source = if is_po(&item.source) {
        normalize_po(source)
    } else {
        source.into()
    };
    let source_node = node(
        "source",
        &item.source,
        json!({"content_hash":digest(source)}),
        vec![],
    );
    let config = node(
        "translation_config",
        "generation",
        json!({
            "engine":"l10n-rust", "engine_version":ENGINE_VERSION,
            "provider":"openai-compatible", "endpoint":endpoint, "model":item.model,
            "source_language":item.source_language, "language":item.language,
            "locale":item.locale, "frontmatter_mode":item.frontmatter,
            "retries":item.retries, "validation":item.validation, "validator_hashes":validators,
        }),
        vec![],
    );
    let context = node(
        "context_bundle",
        "context",
        json!({"content_hash":digest(&item.context)}),
        vec![],
    );
    json!({"root":node("translation_input", &item.source, json!({}), vec![source_node,config,context])})
}

pub fn is_po(path: &str) -> bool {
    matches!(
        Path::new(path).extension().and_then(|s| s.to_str()),
        Some("po" | "pot")
    )
}

pub fn normalize_po(source: &str) -> String {
    let mut lines = source.split('\n').peekable();
    let mut result = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(references) = line.strip_prefix("#: ") {
            let mut refs = references.split_whitespace().collect::<Vec<_>>();
            while let Some(next) = lines.peek().and_then(|l| l.strip_prefix("#: ")) {
                refs.extend(next.split_whitespace());
                lines.next();
            }
            let mut refs = refs
                .into_iter()
                .map(|r| {
                    r.rsplit_once(':')
                        .filter(|(_, n)| n.chars().all(|c| c.is_ascii_digit()))
                        .map_or(r, |(p, _)| p)
                })
                .collect::<Vec<_>>();
            refs.sort_unstable();
            refs.dedup();
            result.push(format!("#: {}", refs.join(" ")));
        } else {
            result.push(line.into());
        }
    }
    result.join("\n")
}

pub fn po_key(entry: &rspolib::POEntry) -> String {
    fingerprint(
        json!({"header":false,"msgctxt":entry.msgctxt,"msgid":entry.msgid,"msgid_plural":entry.msgid_plural}),
    )
}

pub fn po_units(source: &str) -> Result<BTreeMap<String, String>> {
    let file = rspolib::pofile(source)?;
    let mut units: BTreeMap<_, _> = file
        .entries
        .iter()
        .filter(|e| !e.obsolete && !e.msgid.is_empty())
        .map(|e| {
            let sources = if let Some(plural) = &e.msgid_plural {
                vec![&e.msgid, plural]
            } else {
                vec![&e.msgid]
            };
            (po_key(e), fingerprint(json!(sources)))
        })
        .collect();
    units.insert("header".into(), fingerprint(json!(file.metadata)));
    Ok(units)
}

pub fn all(root: &Path) -> Result<Vec<(String, String, Lock)>> {
    let mut locks = Vec::new();
    let directory = safe_path(root, ".glossia")?;
    if !directory.exists() {
        return Ok(locks);
    }
    for entry in ignore::WalkBuilder::new(&directory)
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .build()
    {
        let entry = entry?;
        if !entry.file_type().is_some_and(|t| t.is_file())
            || entry.path().extension().and_then(|s| s.to_str()) != Some("lock")
        {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)?
            .to_string_lossy()
            .to_string();
        safe_path(root, &relative)?;
        let lock: Lock = serde_json::from_slice(&fs::read(entry.path())?)
            .with_context(|| format!("invalid translation lock {relative}"))?;
        let locale = entry
            .path()
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        ensure!(
            relative == path(&lock.source_path, &locale),
            "translation lock path mismatch: {relative}"
        );
        locks.push((relative, locale, lock));
    }
    Ok(locks)
}
