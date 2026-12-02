use anyhow::{bail, ensure, Context, Result};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub source: String,
    pub output: String,
    pub locale: String,
    pub language: String,
    pub source_language: String,
    pub model: String,
    pub context: String,
    pub frontmatter: String,
    pub validation: Vec<String>,
    pub retries: usize,
}

pub fn split_frontmatter(text: &str) -> Result<(Value, &str, &str)> {
    if text.starts_with("---\n") || text.starts_with("---\r\n") {
        let first = text.find('\n').unwrap() + 1;
        let mut offset = first;
        for line in text[first..].split_inclusive('\n') {
            if line.trim_end() == "---" {
                return Ok((
                    serde_yaml::from_str(&text[first..offset])?,
                    &text[..offset + line.len()],
                    &text[offset + line.len()..],
                ));
            }
            offset += line.len();
        }
        bail!("unterminated YAML frontmatter");
    }
    Ok((Value::Mapping(Default::default()), "", text))
}

pub fn safe_path(root: &Path, path: &str) -> Result<PathBuf> {
    ensure!(
        !path.is_empty() && !path.contains(['\\', '\n', '\r']),
        "invalid repository path: {path}"
    );
    let rel = Path::new(path);
    ensure!(
        rel.components().all(|c| matches!(c, Component::Normal(_))),
        "path must stay inside repository: {path}"
    );
    let mut current = root.to_path_buf();
    for component in rel.components() {
        let name = component.as_os_str();
        ensure!(name != ".git" && name != ".struo", "reserved path: {path}");
        current.push(name);
        if let Ok(metadata) = fs::symlink_metadata(&current) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "symlink paths are not allowed: {path}"
            );
        }
    }
    Ok(current)
}

fn matcher(pattern: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()?
        .compile_matcher())
}

fn merge(base: &mut Value, overlay: &Value) -> Result<()> {
    let map = overlay
        .as_mapping()
        .context("L10N frontmatter must be a mapping")?;
    for (key, value) in map {
        match key.as_str() {
            Some(
                "source_language" | "model" | "frontmatter" | "prompt" | "output" | "target_path",
            ) => {
                ensure!(
                    value.as_str().is_some(),
                    "{} must be a string",
                    key.as_str().unwrap()
                );
            }
            Some("exclude" | "validation") => {
                ensure!(
                    value
                        .as_sequence()
                        .is_some_and(|items| items.iter().all(|item| item.as_str().is_some())),
                    "{} must be a list of strings",
                    key.as_str().unwrap()
                );
            }
            Some("retries") => ensure!(
                value.as_u64().is_some_and(|n| n <= 10),
                "retries must be an integer from 0 to 10"
            ),
            Some("check_cmd" | "check_cmds") => {
                bail!("agent check commands are not supported; use validation argv")
            }
            _ => {}
        }
        base.as_mapping_mut()
            .unwrap()
            .insert(key.clone(), value.clone());
    }
    Ok(())
}

fn string<'a>(value: &'a Value, key: &str, default: &'a str) -> &'a str {
    value[key].as_str().unwrap_or(default)
}

fn resolve(root: &Path, dir: &Path, locale: Option<&str>) -> Result<(Value, String)> {
    let mut dirs = dir
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .collect::<Vec<_>>();
    dirs.reverse();
    let mut settings = Value::Mapping(Default::default());
    let mut context = String::new();
    for dir in &dirs {
        let path = dir.join("L10N.md");
        if path.is_file() {
            safe_path(root, &relative(root, &path))?;
            let text = fs::read_to_string(&path)?;
            let (value, _, body) =
                split_frontmatter(&text).with_context(|| path.display().to_string())?;
            merge(&mut settings, &value)?;
            context.push_str(body);
            context.push('\n');
            if !value["glossary"].is_null() {
                context.push_str(&format!(
                    "\nGlossary:\n{}\n",
                    serde_yaml::to_string(&value["glossary"])?
                ));
            }
        }
    }
    if let Some(locale) = locale {
        for dir in dirs {
            let path = dir.join("L10N").join(format!("{locale}.md"));
            if path.is_file() {
                safe_path(root, &relative(root, &path))?;
                let text = fs::read_to_string(path)?;
                let (value, _, body) = split_frontmatter(&text)?;
                // Locale overlays guide translation but cannot change source/output ownership.
                if let Some(model) = value.get("model") {
                    settings["model"] = model.clone();
                }
                if let Some(validation) = value.get("validation") {
                    settings["validation"] = validation.clone();
                }
                context.push_str(body);
                context.push('\n');
                if !value["glossary"].is_null() {
                    context.push_str(&format!(
                        "\nLocale glossary:\n{}\n",
                        serde_yaml::to_string(&value["glossary"])?
                    ));
                }
            }
        }
    }
    Ok((settings, context))
}

fn targets(value: &Value) -> Result<BTreeMap<String, String>> {
    let result = if let Some(list) = value.as_sequence() {
        list.iter()
            .map(|v| {
                v.as_str()
                    .map(|s| (s.to_owned(), s.to_owned()))
                    .context("target locales must be strings")
            })
            .collect::<Result<BTreeMap<_, _>>>()?
    } else if let Some(map) = value.as_mapping() {
        map.iter()
            .map(|(k, v)| {
                Ok((
                    k.as_str().context("invalid locale")?.to_owned(),
                    v.as_str().context("invalid language name")?.to_owned(),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?
    } else {
        bail!("targets must be a locale list or mapping")
    };
    for locale in result.keys() {
        ensure!(
            !locale.is_empty()
                && locale
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "invalid locale: {locale}"
        );
    }
    ensure!(!result.is_empty(), "targets cannot be empty");
    Ok(result)
}

pub fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn plan(root: &Path, locale_filter: Option<&str>) -> Result<Vec<Item>> {
    let files = ignore::WalkBuilder::new(root)
        .hidden(false)
        .follow_links(false)
        .filter_entry(|e| {
            !matches!(
                e.file_name().to_str(),
                Some(".git" | ".glossia" | ".l10n" | ".struo" | "target")
            )
        })
        .build()
        .filter_map(|e| match e {
            Ok(e) if e.file_type().is_some_and(|t| t.is_file()) => Some(Ok(e.into_path())),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut roots = files
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "L10N.md"))
        .collect::<Vec<_>>();
    roots.sort_by_key(|p| p.components().count());
    ensure!(!roots.is_empty(), "no L10N.md found; run l10n init");
    let mut items = BTreeMap::new();
    for config in roots {
        let dir = config.parent().unwrap();
        let text = fs::read_to_string(config)?;
        let (own, _, _) = split_frontmatter(&text)?;
        if own.get("sources").is_none() && own.get("translate").is_none() {
            continue;
        }
        let (settings, _) = resolve(root, dir, None)?;
        let rules = match own.get("translate") {
            Some(v) => v.as_sequence().context("translate must be a list")?.clone(),
            None => vec![own.clone()],
        };
        for rule in rules {
            let mut rule_settings = settings.clone();
            merge(&mut rule_settings, &rule)?;
            let declarations = if let Some(map) = rule_settings["sources"].as_mapping() {
                map.iter()
                    .map(|(k, v)| {
                        Ok((
                            k.as_str()
                                .context("source pattern must be a string")?
                                .to_owned(),
                            Some(
                                v.as_str()
                                    .context("output template must be a string")?
                                    .to_owned(),
                            ),
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else if let Some(list) = rule_settings["sources"].as_sequence() {
                list.iter()
                    .map(|v| {
                        Ok((
                            v.as_str()
                                .context("source pattern must be a string")?
                                .to_owned(),
                            None,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                bail!("sources must be a mapping or list")
            };
            for (pattern, template) in declarations {
                let glob = matcher(&pattern)?;
                let base = pattern
                    .split('/')
                    .take_while(|s| !s.contains(['*', '?', '[', '{']))
                    .collect::<Vec<_>>();
                let base = if pattern.contains(['*', '?', '[', '{']) {
                    PathBuf::from(base.join("/"))
                } else {
                    Path::new(&pattern)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .to_path_buf()
                };
                for source in files.iter().filter(|p| p.starts_with(dir)) {
                    let matched = relative(dir, source);
                    if !glob.is_match(&matched)
                        || source.file_name().is_some_and(|n| n == "L10N.md")
                        || source.components().any(|c| c.as_os_str() == "L10N")
                    {
                        continue;
                    }
                    let (mut effective, _) = resolve(root, source.parent().unwrap(), None)?;
                    // Rule-level overrides take precedence over defaults; deeper context files then override the rule.
                    merge(&mut effective, &rule)?;
                    let mut nested = source.parent().unwrap();
                    let mut deeper = Vec::new();
                    while nested != dir {
                        deeper.push(nested);
                        nested = nested.parent().unwrap();
                    }
                    for nested in deeper.into_iter().rev() {
                        if nested.join("L10N.md").is_file() {
                            let text = fs::read_to_string(nested.join("L10N.md"))?;
                            merge(&mut effective, &split_frontmatter(&text)?.0)?;
                        }
                    }
                    let excluded = effective["exclude"]
                        .as_sequence()
                        .map(|patterns| {
                            patterns
                                .iter()
                                .map(|p| {
                                    matcher(p.as_str().context("exclude must contain strings")?)
                                })
                                .collect::<Result<Vec<_>>>()
                        })
                        .transpose()?
                        .unwrap_or_default();
                    if excluded.iter().any(|g| g.is_match(&matched)) {
                        continue;
                    }
                    for (locale, language) in targets(&effective["targets"])? {
                        if locale_filter.is_some_and(|f| f != locale) {
                            continue;
                        }
                        ensure!(
                            locale != string(&effective, "source_language", "en"),
                            "target locale equals source language"
                        );
                        let (_, locale_context) =
                            resolve(root, source.parent().unwrap(), Some(&locale))?;
                        let mut localized = effective.clone();
                        // Only explicit locale model/validation overrides should replace rule values.
                        for ancestor in source
                            .parent()
                            .unwrap()
                            .ancestors()
                            .take_while(|p| p.starts_with(root))
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                        {
                            let path = ancestor.join("L10N").join(format!("{locale}.md"));
                            if path.is_file() {
                                let value = split_frontmatter(&fs::read_to_string(path)?)?.0;
                                for key in ["model", "validation"] {
                                    if let Some(v) = value.get(key) {
                                        localized[key] = v.clone();
                                    }
                                }
                            }
                        }
                        let relpath = source
                            .strip_prefix(dir.join(&base))?
                            .to_string_lossy()
                            .replace('\\', "/");
                        let stem = source.file_stem().unwrap().to_string_lossy();
                        let ext = source.extension().unwrap_or_default().to_string_lossy();
                        let destination =
                            template.as_deref().or_else(|| effective["output"].as_str());
                        let destination = match destination {
                            Some(t) => t.to_owned(),
                            None => format!(
                                "{}/{{relpath}}",
                                effective["target_path"]
                                    .as_str()
                                    .context("sources require an output or target_path")?
                            ),
                        };
                        let mut output = destination
                            .replace("{locale}", &locale)
                            .replace("{lang}", &locale)
                            .replace("{relpath}", &relpath)
                            .replace("{basename}", &stem)
                            .replace("{ext}", &ext)
                            .replace("**", &relpath)
                            .replace('*', &stem);
                        ensure!(
                            !output.contains(['{', '}']),
                            "unknown output template variable: {output}"
                        );
                        if Path::new(&output).extension().is_none() || output.ends_with('/') {
                            output = format!(
                                "{}/{}",
                                output.trim_end_matches('/'),
                                source.file_name().unwrap().to_string_lossy()
                            );
                        }
                        if output.ends_with(".pot") {
                            output.truncate(output.len() - 1);
                        }
                        safe_path(root, &output)?;
                        let output = relative(root, &dir.join(output));
                        safe_path(root, &output)?;
                        ensure!(
                            !Path::new(&output).components().any(|c| matches!(
                                c.as_os_str().to_str(),
                                Some(".l10n" | ".glossia" | "L10N" | "L10N.md")
                            )),
                            "output would overwrite translation configuration: {output}"
                        );
                        let frontmatter = string(&localized, "frontmatter", "preserve").to_owned();
                        ensure!(
                            matches!(frontmatter.as_str(), "preserve" | "translate"),
                            "frontmatter must be preserve or translate"
                        );
                        let validation = localized["validation"]
                            .as_sequence()
                            .map(|v| {
                                v.iter()
                                    .map(|a| {
                                        a.as_str()
                                            .map(str::to_owned)
                                            .context("validation must be argv strings")
                                    })
                                    .collect::<Result<Vec<_>>>()
                            })
                            .transpose()?
                            .unwrap_or_default();
                        let retries = localized["retries"].as_u64().unwrap_or(2) as usize;
                        ensure!(retries <= 10, "retries cannot exceed 10");
                        let prompt = string(&effective, "prompt", "");
                        items.insert(
                            (relative(root, source), locale.clone()),
                            Item {
                                source: relative(root, source),
                                output,
                                locale,
                                language,
                                source_language: string(&localized, "source_language", "en").into(),
                                model: string(&localized, "model", "gpt-4.1").into(),
                                context: format!("{}\n{}", locale_context, prompt),
                                frontmatter,
                                validation,
                                retries,
                            },
                        );
                    }
                }
            }
        }
    }
    let items = items.into_values().collect::<Vec<_>>();
    let mut outputs = BTreeSet::new();
    let input_paths = items
        .iter()
        .map(|i| i.source.as_str())
        .collect::<BTreeSet<_>>();
    for item in &items {
        ensure!(
            !input_paths.contains(item.output.as_str()),
            "translation output is also a source: {}",
            item.output
        );
        ensure!(
            outputs.insert(&item.output),
            "multiple translations write to {}",
            item.output
        );
    }
    Ok(items)
}
