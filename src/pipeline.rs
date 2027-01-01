use crate::{
    cache::{self, Cache},
    config::{safe_path, Item},
    document::Document,
    locks::{self, Lock, ENGINE_VERSION},
    provider::{IncompleteCompletion, Provider},
};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
};

#[derive(Default, Serialize)]
pub struct Summary {
    pub changed: Vec<String>,
    pub skipped: usize,
    pub translated_units: usize,
    pub cached_units: usize,
    pub resumed_units: usize,
}

fn validate_command(root: &Path, item: &Item, candidate: &str) -> Result<()> {
    if item.validation.is_empty() {
        return Ok(());
    }
    let path = safe_path(root, &item.output)?;
    let previous = match fs::read(&path) {
        Ok(v) => Some(v),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    cache::write(root, &item.output, candidate.as_bytes())?;
    let status = Command::new(&item.validation[0])
        .args(&item.validation[1..])
        .current_dir(root)
        .env("L10N_OUTPUT", &item.output)
        .env("L10N_SOURCE", &item.source)
        .env("L10N_LOCALE", &item.locale)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // Restore the original even when the command could not be started.
    if let Some(bytes) = previous {
        cache::write(root, &item.output, &bytes)?;
    } else {
        fs::remove_file(&path)?;
    }
    ensure!(
        status
            .context("could not execute validation argv")?
            .success(),
        "repository validation command rejected {}",
        item.output
    );
    Ok(())
}

pub fn translate(
    root: &Path,
    plan: &[Item],
    remote_cache: bool,
    locale_filter: Option<&str>,
    checkpoint: Option<&Path>,
    checkpoint_branch: Option<&str>,
    jobs: usize,
) -> Result<Summary> {
    let existing_locks = locks::all(root)?;
    for item in plan {
        for (path, locale, lock) in &existing_locks {
            ensure!(
                lock.output_path != item.output
                    || (lock.source_path == item.source && locale == &item.locale),
                "{} is owned by lock {path}; reconcile that lock before reassigning its output",
                item.output
            );
        }
    }
    let provider = Provider::new()?;
    let cache = Cache::new(root, remote_cache);
    // Validators temporarily write into the shared repository, and checkpoint
    // programs may publish to a shared Git ref. Neither may overlap locally.
    let persistence = Mutex::new(());
    let translate_file = |item: &Item| -> Result<_> {
        let mut summary = Summary::default();
        let mut pending = Vec::new();
        let source = fs::read_to_string(safe_path(root, &item.source)?)?;
        let validators = item
            .validation
            .iter()
            .map(|arg| {
                let path = root.join(arg);
                if path.is_file() {
                    fs::read(path).map(|b| blake3::hash(&b).to_hex().to_string())
                } else {
                    Ok(String::new())
                }
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        let tree = locks::tree(item, &source, &provider.endpoint, &validators);
        let lock = Lock::read(root, &item.source, &item.locale)?;
        let current = match fs::read(safe_path(root, &item.output)?) {
            Ok(v) => Some(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(entry) = &lock {
            ensure!(
                entry.output_path == item.output,
                "output mapping changed for {}; move or remove its lock explicitly",
                item.source
            );
            if let Some(bytes) = &current {
                let actual = locks::digest(bytes);
                if entry.hash == tree["root"]["hash"] {
                    // Preserve external edits without blessing them as a new generated baseline.
                    summary.skipped += 1;
                    return Ok((summary, pending));
                }
                ensure!(
                    entry.output_hash == actual,
                    "{} has manual changes and stale inputs; reconcile it before translating",
                    item.output
                );
            }
            ensure!(
                entry
                    .metadata
                    .get("protection_state")
                    .and_then(|v| v.as_str())
                    != Some("active"),
                "{} has an active protection lock; reconcile it explicitly before translating",
                item.output
            );
        }
        let mut doc = Document::parse(
            &source,
            &item.source,
            &item.frontmatter,
            !item.validation.is_empty(),
        )
        .with_context(|| item.source.clone())?;
        if let (Some(lock), Some(output)) = (&lock, &current) {
            if locks::is_po(&item.source) && lock.context_matches(&tree) {
                if let Some(units) = &lock.po_units {
                    doc.reuse_po(std::str::from_utf8(output)?, units)?;
                }
            }
        }
        if locks::is_po(&item.source) {
            let existing = current.as_deref().map(std::str::from_utf8).transpose()?;
            doc.pin_po_header(existing, &item.locale, provider.structured_output);
        }
        let unit_key = |unit: &String| {
            cache::hash(&(
                "l10n-unit",
                ENGINE_VERSION,
                &provider.endpoint,
                &item.model,
                Provider::prompt(item),
                unit,
            ))
        };
        let keys = doc
            .key_units()
            .iter()
            .map(unit_key)
            .collect::<Result<Vec<_>>>()?;
        let mut translated = keys
            .iter()
            .map(|key| cache.get(key))
            .collect::<Result<Vec<_>>>()?;
        let mut legacy = None;
        if let Some(units) = doc.legacy_units() {
            let old_keys = units.iter().map(unit_key).collect::<Result<Vec<_>>>()?;
            let old_values = old_keys
                .iter()
                .map(|key| cache.get(key))
                .collect::<Result<Vec<_>>>()?;
            for (value, restored) in translated.iter_mut().zip(doc.reuse_legacy(&old_values)?) {
                if value.is_none() {
                    *value = restored;
                }
            }
            let path = safe_path(
                root,
                &format!(
                    ".l10n/resume/{}.json",
                    cache::hash(&("l10n-resume", &tree, &old_keys))?
                ),
            )?;
            legacy = Some((path, old_values));
        }
        summary.cached_units += translated.iter().filter(|t| t.is_some()).count();
        // Drafts belong to this exact file/input, not shared translation memory.
        // Recheck each piece; whole-file and repository validation still gate publication.
        let resume = format!(
            ".l10n/resume/{}.json",
            cache::hash(&("l10n-resume", &tree, &keys))?
        );
        let resume_path = safe_path(root, &resume)?;
        if resume_path.is_file() {
            let draft: Vec<Option<String>> = serde_json::from_slice(&fs::read(&resume_path)?)
                .context("invalid translation draft")?;
            ensure!(
                draft.len() == translated.len(),
                "translation draft length mismatch"
            );
            for (index, candidate) in draft.into_iter().enumerate() {
                if translated[index].is_none()
                    || translated[index]
                        .as_deref()
                        .is_some_and(|text| doc.validate_unit(index, text).is_err())
                {
                    if let Some(text) =
                        candidate.filter(|text| doc.validate_unit(index, text).is_ok())
                    {
                        if translated[index].is_some() {
                            summary.cached_units = summary.cached_units.saturating_sub(1);
                        }
                        translated[index] = Some(text);
                        summary.resumed_units += 1;
                    }
                }
            }
        }
        let legacy_resume = if let Some((path, mut old_values)) = legacy {
            if path.is_file() {
                let draft: Vec<Option<String>> = serde_json::from_slice(&fs::read(&path)?)
                    .context("invalid legacy translation draft")?;
                ensure!(
                    draft.len() == old_values.len(),
                    "legacy translation draft length mismatch"
                );
                for (value, restored) in old_values.iter_mut().zip(draft) {
                    if value.is_none() {
                        *value = restored;
                    }
                }
                for (index, restored) in doc.reuse_legacy(&old_values)?.into_iter().enumerate() {
                    if translated[index].is_none()
                        || translated[index]
                            .as_deref()
                            .is_some_and(|text| doc.validate_unit(index, text).is_err())
                    {
                        if let Some(text) = restored {
                            if translated[index].is_some() {
                                summary.cached_units = summary.cached_units.saturating_sub(1);
                            }
                            translated[index] = Some(text);
                            summary.resumed_units += 1;
                        }
                    }
                }
            }
            Some(path)
        } else {
            None
        };
        let mut feedback = None;
        let mut accepted = None;
        let mut batch_size = 40;
        for attempt in 0..=item.retries {
            let mut retry_batch_size = batch_size;
            let result = (|| -> Result<String> {
                let missing = translated
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| v.is_none().then_some(i))
                    .collect::<Vec<_>>();
                let mut start = 0;
                let mut invalid = None;
                while start < missing.len() {
                    let mut end = start;
                    let mut bytes = 0;
                    while end < missing.len()
                        && end - start < batch_size
                        && (bytes < 6000 || end == start)
                    {
                        bytes += doc.units[missing[end]].len();
                        end += 1;
                    }
                    let units = missing[start..end]
                        .iter()
                        .map(|i| doc.completion_unit(*i, attempt > 0))
                        .collect::<Result<Vec<_>>>()?;
                    match provider.translate(item, &doc, &units, feedback.as_deref()) {
                        Ok(output) => {
                            summary.translated_units += output.len();
                            for (index, text) in missing[start..end].iter().zip(output) {
                                // Keep valid pieces on both sides of a rejection for the next attempt.
                                match doc.restore_completion(*index, &text, attempt > 0).and_then(
                                    |text| {
                                        doc.validate_unit(*index, &text)?;
                                        Ok(text)
                                    },
                                ) {
                                    Ok(text) => translated[*index] = Some(text),
                                    Err(error) => {
                                        // Describe a zero-entry PO reply from its raw text, without the text.
                                        let shape = locks::is_po(&item.source)
                                            .then(|| crate::document::po_zero_entry_shape(&text))
                                            .flatten();
                                        invalid.get_or_insert(match shape {
                                            Some(shape) => {
                                                crate::document::with_log_note(error, &shape)
                                            }
                                            None => error,
                                        });
                                    }
                                }
                            }
                            if translated.iter().any(Option::is_some) {
                                cache::write(root, &resume, &serde_json::to_vec(&translated)?)?;
                                eprintln!(
                                    "Translation draft for {}: {}/{} units staged ({} resumed)",
                                    item.output,
                                    translated.iter().filter(|text| text.is_some()).count(),
                                    translated.len(),
                                    summary.resumed_units
                                );
                            }
                        }
                        Err(error) => {
                            // Discard incomplete responses entirely. On the next
                            // existing retry, halve the failed request's unit
                            // count rather than repeating an identical batch.
                            if error.is::<IncompleteCompletion>() {
                                retry_batch_size = retry_batch_size.min(units.len().div_ceil(2));
                            }
                            invalid.get_or_insert(error);
                        }
                    }
                    // Attempt every batch before spending another file-level retry.
                    start = end;
                }
                if let Some(error) = invalid {
                    return Err(error);
                }
                let values = translated
                    .iter()
                    .map(|t| t.clone().context("missing translation unit"))
                    .collect::<Result<Vec<_>>>()?;
                // Revalidate cached pieces too; assembly and repository validation
                // still gate translation memory, outputs, locks and checkpoints.
                // When a cached value fails in one context of a shared unit key,
                // clear every occurrence holding that value so a later occurrence
                // cannot write the broken translation back to cache or checkpoints.
                let mut invalid = None;
                for (index, value) in values.iter().enumerate() {
                    if let Err(error) = doc.validate_unit(index, value) {
                        let key = &keys[index];
                        for (other, slot) in translated.iter_mut().enumerate() {
                            if &keys[other] == key && slot.as_deref() == Some(value.as_str()) {
                                *slot = None;
                            }
                        }
                        invalid.get_or_insert(error);
                    }
                }
                if let Some(error) = invalid {
                    return Err(error);
                }
                let rendered = doc.render(&values).and_then(|rendered| {
                    let _guard = persistence.lock().unwrap();
                    validate_command(root, item, &rendered)?;
                    Ok(rendered)
                });
                // A whole-file rejection cannot identify which pieces need repair.
                if rendered.is_err() {
                    if resume_path.is_file() {
                        fs::remove_file(&resume_path)?;
                    }
                    if let Some(path) = legacy_resume.as_ref().filter(|path| path.is_file()) {
                        fs::remove_file(path)?;
                    }
                    translated.fill(None);
                }
                rendered
            })();
            match result {
                Ok(output) => {
                    accepted = Some(output);
                    break;
                }
                Err(error) if attempt < item.retries => {
                    if retry_batch_size < batch_size {
                        eprintln!(
                            "Reducing incomplete completion retry batch for {}: {} -> {} units",
                            item.output, batch_size, retry_batch_size
                        );
                        batch_size = retry_batch_size;
                    }
                    feedback = Some(crate::document::retry_feedback(&error));
                    eprintln!(
                        "Retrying {} after validation/provider failure ({}/{}): {error:#}",
                        item.output,
                        attempt + 1,
                        item.retries
                    );
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("translation failed for {}", item.output))
                }
            }
        }
        let output = accepted.context("no accepted translation")?;
        let _guard = persistence.lock().unwrap();
        // A unit key can appear in more than one context (such as inside emphasis
        // and inside a heading). Only persist a value under that key when it
        // validates in every context where the key appears in this document.
        let mut positions = std::collections::HashMap::<&String, Vec<usize>>::new();
        for (index, key) in keys.iter().enumerate() {
            positions.entry(key).or_default().push(index);
        }
        let mut units = std::collections::BTreeMap::<&String, &str>::new();
        for (key, indices) in &positions {
            let chosen = if indices.len() == 1 {
                translated[indices[0]].as_deref()
            } else {
                let first = translated[indices[0]].as_deref();
                if indices
                    .iter()
                    .all(|&index| translated[index].as_deref() == first)
                {
                    first
                } else {
                    indices.iter().find_map(|&index| {
                        let text = translated[index].as_deref()?;
                        indices
                            .iter()
                            .all(|&other| other == index || doc.validate_unit(other, text).is_ok())
                            .then_some(text)
                    })
                }
            };
            if let Some(text) = chosen {
                units.insert(*key, text);
            }
        }
        for (key, text) in &units {
            cache.put(key, text)?;
        }
        if resume_path.is_file() {
            fs::remove_file(&resume_path)?;
        }
        if let Some(path) = legacy_resume.as_ref().filter(|path| path.is_file()) {
            fs::remove_file(path)?;
        }
        let entry = Lock::new(item, tree, &output, &source, root)?;
        if let Some(branch) = checkpoint_branch {
            let record = serde_json::json!({"lock": entry, "output": output, "units": units});
            crate::checkpoint::publish(root, branch, &record)
                .with_context(|| format!("file checkpoint failed for {}", item.output))?;
        }
        if let Some(program) = checkpoint {
            use std::io::Write;
            let record = serde_json::json!({"lock": entry, "output": output, "units": units});
            let mut child = Command::new(program)
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .context("could not start file checkpoint program")?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(&record)?)?;
            ensure!(
                child.wait()?.success(),
                "file checkpoint failed for {}",
                item.output
            );
        }
        if current.as_deref() != Some(output.as_bytes()) {
            summary.changed.push(item.output.clone());
            pending.push((item.output.clone(), Some(output.into_bytes())));
        }
        let lock_path = locks::path(&item.source, &item.locale);
        summary.changed.push(lock_path.clone());
        pending.push((
            lock_path,
            Some(format!("{}\n", serde_json::to_string_pretty(&entry)?).into_bytes()),
        ));
        Ok((summary, pending))
    };
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let mut completed = std::thread::scope(|scope| {
        let workers = (0..jobs.min(plan.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut completed = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = plan.get(index) else {
                            break;
                        };
                        let result = translate_file(item);
                        if result.is_err() {
                            // Let in-flight files finish and checkpoint, but start no new work.
                            failed.store(true, Ordering::Relaxed);
                        }
                        completed.push((index, result));
                    }
                    completed
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("translation worker panicked"))
            .collect::<Vec<_>>()
    });
    // Keep reports and final writes in plan order, independent of completion order.
    completed.sort_by_key(|(index, _)| *index);
    let mut summary = Summary::default();
    let mut pending = Vec::new();
    for (_, result) in completed {
        let (file, writes) = result?;
        summary.changed.extend(file.changed);
        summary.skipped += file.skipped;
        summary.translated_units += file.translated_units;
        summary.cached_units += file.cached_units;
        summary.resumed_units += file.resumed_units;
        pending.extend(writes);
    }
    // Retire outputs only when the source was deleted, not for a locale-filtered run or a changed mapping.
    for (lock_path, locale, entry) in existing_locks {
        if safe_path(root, &entry.source_path)?.exists()
            || locale_filter.is_some_and(|filter| filter != locale)
        {
            continue;
        }
        ensure!(
            entry
                .metadata
                .get("protection_state")
                .and_then(|v| v.as_str())
                != Some("active"),
            "refusing to delete an actively protected translation {}",
            entry.output_path
        );
        let path = entry.output_path;
        let output = safe_path(root, &path)?;
        if output.is_file() {
            ensure!(
                locks::digest(fs::read(&output)?) == entry.output_hash,
                "refusing to delete manually edited translation {path}"
            );
            summary.changed.push(path.clone());
            // Deletions are applied only after every candidate has passed validation.
            pending.push((path.clone(), None));
        }
        summary.changed.push(lock_path.clone());
        pending.push((lock_path, None));
    }
    for (path, bytes) in pending {
        if let Some(bytes) = bytes {
            cache::write(root, &path, &bytes)?;
        } else {
            fs::remove_file(safe_path(root, &path)?)?;
        }
    }
    cache::write(
        root,
        ".l10n/report.json",
        format!("{}\n", serde_json::to_string_pretty(&summary)?).as_bytes(),
    )?;
    if let Ok(output) = std::env::var("GITHUB_OUTPUT") {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(output)?;
        writeln!(file, "changed={}", !summary.changed.is_empty())?;
    }
    Ok(summary)
}
