use anyhow::{bail, ensure, Context, Result};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use regex::Regex;
use serde_json::Value;
use std::{collections::BTreeMap, ops::Range, path::Path};

enum Content {
    Ranges {
        source: String,
        ranges: Vec<Range<usize>>,
    },
    Json(Value),
    Yaml(serde_yaml::Value),
    Po {
        catalog: Box<rspolib::POFile>,
        missing: Vec<usize>,
        reuse_header: bool,
    },
    Whole,
}

pub struct Document {
    content: Content,
    pub units: Vec<String>,
    format: String,
    original: String,
    legacy_ranges: Option<Vec<Range<usize>>>,
    // Language and plural rules of the existing target catalog. Models often
    // omit or vary them per unit, which must not block valid translations.
    po_header: Vec<(String, String)>,
    // Fallback CLDR cardinal Plural-Forms derived from the target locale when
    // the existing target catalog has no usable nplurals (or does not exist yet).
    // Applied only when a translated unit omits Plural-Forms or leaves it blank.
    po_default_plural_forms: Option<&'static str>,
}

impl Document {
    pub fn parse(
        source: &str,
        path: &str,
        frontmatter: &str,
        custom_validation: bool,
    ) -> Result<Self> {
        let format = Path::new(path)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let mut units = Vec::new();
        let mut legacy_ranges = None;
        let content = match format.as_str() {
            "json" => {
                let value = serde_json::from_str(source).context("invalid source JSON")?;
                collect_json(&value, &mut units);
                Content::Json(value)
            }
            "yaml" | "yml" => {
                let value = serde_yaml::from_str(source).context("invalid source YAML")?;
                collect_yaml(&value, &mut units);
                Content::Yaml(value)
            }
            "md" | "markdown" => {
                let (header, body, nimble) = markdown_parts(source)?;
                let offset = header.len();
                let mut ranges = Vec::new();
                if frontmatter == "translate" && !header.is_empty() {
                    if nimble {
                        ranges.extend(nimble_ranges(header)?);
                    } else {
                        // Frontmatter is a separate YAML document and validated before publication.
                        let first = header.find('\n').unwrap() + 1;
                        let end = header[..header.len().saturating_sub(1)]
                            .rfind("---")
                            .context("missing frontmatter delimiter")?;
                        // Keep the closing delimiter's line break outside model-controlled text.
                        let end = first + header[first..end].trim_end_matches(['\r', '\n']).len();
                        if first < end {
                            ranges.push(first..end);
                        }
                    }
                }
                let mut text_ranges = Vec::new();
                let mut literal_ranges = Vec::new();
                let mut emphasis = Vec::new();
                let mut inline_syntax = Vec::new();
                let mut code = false;
                let mut autolink = false;
                for (event, range) in Parser::new_ext(
                    body,
                    Options::ENABLE_TABLES
                        | Options::ENABLE_STRIKETHROUGH
                        | Options::ENABLE_FOOTNOTES
                        | Options::ENABLE_HEADING_ATTRIBUTES,
                )
                .into_offset_iter()
                {
                    match event {
                        Event::Start(Tag::CodeBlock(_)) => code = true,
                        Event::End(TagEnd::CodeBlock) => code = false,
                        Event::Start(Tag::Link { link_type, .. }) => {
                            autolink = matches!(
                                link_type,
                                pulldown_cmark::LinkType::Autolink
                                    | pulldown_cmark::LinkType::Email
                            )
                        }
                        Event::End(TagEnd::Link) => autolink = false,
                        Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {
                            emphasis.push(range.start + offset..range.end + offset);
                        }
                        Event::Code(_) if !code => {
                            inline_syntax.push(range.start + offset..range.end + offset);
                        }
                        Event::Text(text) if !code && !autolink => {
                            if !text.chars().any(char::is_alphanumeric) {
                                literal_ranges.push(range.clone());
                            }
                            text_ranges.push(range);
                        }
                        _ => {}
                    }
                }
                // Phoenix component tags are not standard HTML to the Markdown parser.
                // Find their syntax separately from child prose and surrounding text.
                let mut components = component_tags(body, &text_ranges)?;
                inline_syntax.extend(
                    components
                        .iter()
                        .map(|range| range.start + offset..range.end + offset),
                );
                // Entity spellings can contain letters even when their visible text
                // is punctuation. Keep those literal spans outside translation units.
                components.extend(literal_ranges);
                components.sort_by_key(|range| range.start);
                for range in text_ranges {
                    let mut start = range.start;
                    for tag in &components {
                        if tag.end <= start {
                            continue;
                        }
                        if tag.start >= range.end {
                            break;
                        }
                        if start < tag.start
                            && body[start..tag.start].chars().any(char::is_alphanumeric)
                        {
                            ranges.push(start + offset..tag.start + offset);
                        }
                        start = tag.end.min(range.end);
                    }
                    if start < range.end
                        && body[start..range.end].chars().any(char::is_alphanumeric)
                    {
                        ranges.push(start + offset..range.end + offset);
                    }
                }
                ranges.sort_by_key(|r| r.start);
                // Boundary whitespace belongs to Markdown syntax, not translated prose.
                // Keeping it in the source prevents trimmed responses changing delimiters.
                let punctuation = Regex::new(r"^[\p{P}\p{S}\s]+|[\p{P}\p{S}\s]+$")?;
                for range in ranges.iter_mut().filter(|range| range.start >= offset) {
                    let text = &source[range.clone()];
                    range.end = range.start + text.trim_end().len();
                    range.start += text.len() - text.trim_start().len();
                    // Punctuation outside emphasis determines delimiter flanking too.
                    // Keep it literal so independently valid neighboring units compose.
                    let text = &source[range.clone()];
                    let mut candidate = range.clone();
                    for edge in punctuation.find_iter(text) {
                        if edge.start() == 0 && emphasis.iter().any(|e| e.end == range.start) {
                            candidate.start += edge.end();
                        }
                        if edge.end() == text.len() && emphasis.iter().any(|e| e.start == range.end)
                        {
                            candidate.end -= edge.len();
                        }
                    }
                    // Never cut a placeholder or URL into an unprotected partial token.
                    if candidate != *range
                        && validate_tokens(text, &source[candidate.clone()]).is_ok()
                    {
                        *range = candidate;
                    }
                }
                // Inline syntax belongs to the phrase around it. Splitting at code
                // or component tags strands articles and conjunctions with no
                // standalone translation. Preserve syntax through validation.
                let mut spans = ranges
                    .iter()
                    .cloned()
                    .map(|range| (range, false))
                    .collect::<Vec<_>>();
                spans.extend(inline_syntax.into_iter().map(|range| (range, true)));
                spans.sort_by_key(|(range, _)| range.start);
                let mut grouped: Vec<(Range<usize>, bool, bool)> = Vec::new();
                for (range, is_inline) in spans {
                    if let Some((previous, has_inline, has_prose)) = grouped.last_mut() {
                        if (*has_inline || is_inline)
                            && (range.start <= previous.end
                                || source[previous.end..range.start]
                                    .chars()
                                    .all(|c| c == ' ' || c == '\t'))
                        {
                            previous.end = previous.end.max(range.end);
                            *has_inline |= is_inline;
                            *has_prose |= !is_inline;
                            continue;
                        }
                    }
                    grouped.push((range, is_inline, !is_inline));
                }
                let grouped = grouped
                    .into_iter()
                    .filter_map(|(range, _, prose)| prose.then_some(range))
                    .collect::<Vec<_>>();
                if grouped != ranges {
                    legacy_ranges = Some(ranges);
                    ranges = grouped;
                }
                units.extend(ranges.iter().map(|r| source[r.clone()].to_owned()));
                Content::Ranges {
                    source: source.into(),
                    ranges,
                }
            }
            "txt" | "text" => {
                let mut ranges = Vec::new();
                let mut offset = 0;
                for part in source.split_inclusive('\n') {
                    let text = part.trim_end_matches(['\n', '\r']);
                    if !text.trim().is_empty() {
                        ranges.push(offset..offset + text.len());
                        units.push(text.into());
                    }
                    offset += part.len();
                }
                Content::Ranges {
                    source: source.into(),
                    ranges,
                }
            }
            "strings" => {
                let mut ranges = apple_entries(source)?.into_values().collect::<Vec<_>>();
                ranges.sort_by_key(|range| range.start);
                units.extend(ranges.iter().map(|range| source[range.clone()].to_owned()));
                Content::Ranges {
                    source: source.into(),
                    ranges,
                }
            }
            "po" | "pot" => {
                let catalog = parse_po(source)?;
                let missing = catalog
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !entry.obsolete && !entry.msgid.is_empty())
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                units = po_units(&catalog, &missing);
                // Even an empty catalog needs its target-language header translated.
                if units.is_empty() {
                    units.push(po_string(&catalog));
                }
                Content::Po {
                    catalog: Box::new(catalog),
                    missing,
                    reuse_header: false,
                }
            }
            ext if custom_validation || ext == "xml" => {
                units.push(source.into());
                Content::Whole
            }
            _ => bail!("no built-in adapter for .{format}; declare validation argv in L10N.md"),
        };
        Ok(Self {
            content,
            units,
            format,
            original: source.into(),
            legacy_ranges,
            po_header: Vec::new(),
            po_default_plural_forms: None,
        })
    }

    pub fn key_units(&self) -> Vec<String> {
        if matches!(self.content, Content::Po { .. }) {
            self.units
                .iter()
                .map(|unit| crate::locks::normalize_po(unit))
                .collect()
        } else {
            self.units.clone()
        }
    }

    pub fn legacy_units(&self) -> Option<Vec<String>> {
        if let Some(ranges) = &self.legacy_ranges {
            return Some(
                ranges
                    .iter()
                    .map(|range| self.original[range.clone()].to_owned())
                    .collect(),
            );
        }
        if matches!(self.content, Content::Po { .. }) && self.key_units() != self.units {
            return Some(self.units.clone());
        }
        None
    }

    pub fn reuse_legacy(&self, values: &[Option<String>]) -> Result<Vec<Option<String>>> {
        if matches!(self.content, Content::Po { .. }) {
            ensure!(
                values.len() == self.units.len(),
                "legacy translation unit count mismatch"
            );
            return Ok(values
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    value
                        .as_ref()
                        .filter(|text| self.validate_unit(index, text).is_ok())
                        .cloned()
                })
                .collect());
        }
        let fragments = self.legacy_ranges.as_ref().context("no legacy fragments")?;
        ensure!(
            values.len() == fragments.len(),
            "legacy fragment count mismatch"
        );
        let Content::Ranges { ranges, .. } = &self.content else {
            bail!("legacy fragments require source ranges")
        };
        let mut restored = Vec::new();
        for (index, range) in ranges.iter().enumerate() {
            let mut candidate = self.original[range.clone()].to_owned();
            let mut complete = true;
            for (fragment, value) in
                fragments.iter().zip(values).rev().filter(|(fragment, _)| {
                    fragment.start >= range.start && fragment.end <= range.end
                })
            {
                match value.as_ref().filter(|value| {
                    validate_tokens(&self.original[fragment.clone()], value).is_ok()
                }) {
                    Some(value) => candidate.replace_range(
                        fragment.start - range.start..fragment.end - range.start,
                        value,
                    ),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            restored.push(
                (complete && self.validate_unit(index, &candidate).is_ok()).then_some(candidate),
            );
        }
        Ok(restored)
    }

    pub fn completion_unit(&self, index: usize, repair: bool) -> Result<String> {
        if matches!(self.format.as_str(), "md" | "markdown") {
            let text = delimit_urls(&self.units[index])?;
            Ok(if repair {
                shield_inline_code(&text, index).0
            } else {
                text
            })
        } else {
            Ok(self.units[index].clone())
        }
    }

    /// Use the existing target catalog's valid Language and Plural-Forms for every unit.
    /// Without a Language there, use the locale in gettext's spelling: units are
    /// translated separately, so models need not return the same one in each.
    /// Structured requests need the plural rule before translation. For full PO
    /// replies the locale rule remains a fallback for a missing or blank header.
    pub fn pin_po_header(&mut self, output: Option<&str>, locale: &str, structured: bool) {
        if !matches!(self.content, Content::Po { .. }) {
            return;
        }
        self.po_header.clear();
        self.po_default_plural_forms = None;
        let mut language = locale.replace('-', "_");
        let mut has_plural_forms = false;
        if let Some(previous) = output.and_then(|text| parse_po(text).ok()) {
            if let Some(existing) = previous
                .metadata
                .get("Language")
                .filter(|value| !value.trim().is_empty())
            {
                language.clone_from(existing);
            }
            if let Some(forms) = previous
                .metadata
                .get("Plural-Forms")
                .filter(|value| po_nplurals(value).is_some_and(|count| count > 0))
            {
                self.po_header.push(("Plural-Forms".into(), forms.clone()));
                has_plural_forms = true;
            }
        }
        self.po_header.push(("Language".into(), language));
        if !has_plural_forms {
            self.po_default_plural_forms = default_plural_forms(locale);
            if structured {
                if let Some(forms) = self.po_default_plural_forms {
                    self.po_header.push(("Plural-Forms".into(), forms.into()));
                }
            }
        }
    }

    pub fn supports_po_values(&self) -> bool {
        matches!(&self.content, Content::Po { catalog, .. } if !po_has_plural(catalog)
            || self.po_header.iter().any(|(key, _)| key == "Plural-Forms"))
    }

    // Keep complete PO units for validation, drafts and cache reuse. Only the
    // provider boundary expands an entry into its target-language forms.
    pub fn translate_po_values(
        &self,
        units: &[String],
        translate: impl FnOnce(&[Value]) -> Result<Vec<String>>,
    ) -> Result<Vec<String>> {
        let forms = self
            .po_header
            .iter()
            .find(|(key, _)| key == "Plural-Forms")
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        let mut catalogs = units
            .iter()
            .map(|unit| parse_po(unit))
            .collect::<Result<Vec<_>>>()?;
        let mut inputs = Vec::new();
        let mut slots = Vec::new();
        let mut examples = Vec::new();
        if catalogs.iter().any(po_has_plural) {
            let count = po_nplurals(forms)
                .filter(|n| (1..=100).contains(n))
                .context("invalid target gettext plural count")?;
            examples = vec![Vec::new(); count];
            for n in 0..1000 {
                if let Some(i) = eval_plural_expression(forms, count, n) {
                    if examples[i].len() < 3 {
                        examples[i].push(n);
                    }
                }
            }
        }
        for catalog in &mut catalogs {
            catalog.metadata_is_fuzzy = false;
            catalog.metadata.extend(self.po_header.iter().cloned());
            for entry in catalog
                .entries
                .iter_mut()
                .filter(|e| !e.obsolete && !e.msgid.is_empty())
            {
                entry.flags.retain(|flag| flag != "fuzzy");
                let mut input = serde_json::json!({"text": entry.msgid, "context": entry.msgctxt, "comment": entry.comment});
                if let Some(plural) = &entry.msgid_plural {
                    entry.msgstr = None;
                    entry.msgstr_plural = vec![String::new(); examples.len()];
                    slots.extend(&mut entry.msgstr_plural);
                    for (index, counts) in examples.iter().enumerate() {
                        input["text"] = Value::String(if counts.as_slice() == [1] {
                            entry.msgid.clone()
                        } else {
                            plural.clone()
                        });
                        input["counts"] = serde_json::json!(counts);
                        input["form"] = index.into();
                        inputs.push(input.clone());
                    }
                } else {
                    slots.push(entry.msgstr.insert(String::new()));
                    inputs.push(input);
                }
            }
        }
        if !inputs.is_empty() {
            for (slot, value) in slots.into_iter().zip(translate(&inputs)?) {
                // A legacy catalog reply must not become visible UI text. Leave
                // its slot empty so validation retries just that entry.
                if !value
                    .lines()
                    .any(|line| line.trim_start().starts_with("msgid \""))
                {
                    *slot = value;
                }
            }
        }
        Ok(catalogs.iter().map(po_string).collect())
    }

    fn pinned_po(&self, index: usize, output: &str) -> String {
        // Unparseable or empty output stays as is and fails validation.
        let Ok(mut catalog) = parse_po(output) else {
            return output.to_owned();
        };
        if output.trim().is_empty() {
            return output.to_owned();
        }
        po_select_source_entry(&self.units[index], &mut catalog);
        catalog.metadata.extend(self.po_header.iter().cloned());
        if let Some(forms) = self.po_default_plural_forms {
            if po_has_plural(&catalog)
                && catalog
                    .metadata
                    .get("Plural-Forms")
                    .is_none_or(|value| value.trim().is_empty())
            {
                catalog
                    .metadata
                    .insert("Plural-Forms".into(), forms.to_owned());
            }
        }
        po_string(&catalog)
    }

    pub fn restore_completion(&self, index: usize, output: &str, repair: bool) -> Result<String> {
        if matches!(self.content, Content::Po { .. }) {
            return Ok(self.pinned_po(index, output));
        }
        if repair && matches!(self.format.as_str(), "md" | "markdown") {
            let text = delimit_urls(&self.units[index])?;
            let (shielded, codes) = shield_inline_code(&text, index);
            if !codes.is_empty() {
                // Reject missing, repeated or unknown markers before decoding.
                // Restored code must still pass ordinary in-context validation.
                validate_tokens(&shielded, output)
                    .with_context(|| format!("invalid translation unit {}", index + 1))?;
                let mut restored = output.to_owned();
                for (marker, code) in codes {
                    restored = restored.replace(&marker, &code);
                }
                return Ok(restored);
            }
        }
        Ok(output.to_owned())
    }

    pub fn validate_unit(&self, index: usize, output: &str) -> Result<()> {
        let source = &self.units[index];
        if matches!(self.content, Content::Po { .. }) {
            validate_po(source, &self.pinned_po(index, output), false)
        } else {
            validate_tokens(source, output).and_then(|()| {
                if matches!(self.format.as_str(), "md" | "markdown") {
                    if let Content::Ranges { source, ranges } = &self.content {
                        // Validate in context: an isolated fragment can parse differently.
                        // Reject only this unit before it discards valid neighboring work.
                        let mut candidate = source.clone();
                        candidate.replace_range(ranges[index].clone(), output);
                        self.validate(&candidate)?;
                    }
                }
                Ok(())
            })
        }
        .with_context(|| format!("invalid translation unit {}", index + 1))
    }

    pub fn reuse_po(&mut self, output: &str, stored: &BTreeMap<String, String>) -> Result<()> {
        let current = crate::locks::po_units(&self.original)?;
        // A changed header may change plural rules or other catalog-wide semantics.
        if stored.get("header") != current.get("header") {
            return Ok(());
        }
        let mut catalog = parse_po(self.original.as_str())?;
        let previous = parse_po(output)?;
        let mut missing = Vec::new();
        for (index, entry) in catalog.entries.iter_mut().enumerate() {
            if entry.obsolete || entry.msgid.is_empty() {
                continue;
            }
            let key = crate::locks::po_key(entry);
            let old = previous
                .entries
                .iter()
                .find(|e| !e.obsolete && crate::locks::po_key(e) == key);
            if let Some(old) = old.filter(|e| {
                stored.get(&key) == current.get(&key)
                    && !e.fuzzy()
                    && if e.msgid_plural.is_some() {
                        !e.msgstr_plural.is_empty()
                            && e.msgstr_plural.iter().all(|s| !s.trim().is_empty())
                    } else {
                        e.msgstr.as_ref().is_some_and(|s| !s.trim().is_empty())
                    }
            }) {
                entry.msgstr = old.msgstr.clone();
                entry.msgstr_plural = old.msgstr_plural.clone();
                entry.flags.retain(|f| f != "fuzzy");
            } else {
                missing.push(index);
            }
        }
        catalog.metadata = previous.metadata;
        catalog.metadata_is_fuzzy = previous.metadata_is_fuzzy;
        self.units = po_units(&catalog, &missing);
        self.content = Content::Po {
            catalog: Box::new(catalog),
            missing,
            reuse_header: true,
        };
        Ok(())
    }

    pub fn render(&self, translations: &[String]) -> Result<String> {
        ensure!(
            translations.len() == self.units.len(),
            "translation count mismatch"
        );
        let mut values = translations.iter();
        let output = match &self.content {
            Content::Po {
                catalog,
                missing,
                reuse_header,
            } => {
                let mut catalog = catalog.as_ref().clone();
                catalog.metadata.extend(self.po_header.iter().cloned());
                for (position, translation) in translations.iter().enumerate() {
                    self.validate_unit(position, translation)?;
                    let subset = parse_po(self.pinned_po(position, translation).as_str())?;
                    if position == 0 && !reuse_header {
                        // Choose one translated header, never a last-response-wins merge.
                        catalog.metadata = subset.metadata.clone();
                        catalog.metadata_is_fuzzy = subset.metadata_is_fuzzy;
                    } else {
                        let current = catalog
                            .metadata
                            .get("Plural-Forms")
                            .filter(|value| po_nplurals(value).is_some_and(|count| count > 0));
                        let next = subset
                            .metadata
                            .get("Plural-Forms")
                            .filter(|value| po_nplurals(value).is_some_and(|count| count > 0));
                        match (current, next) {
                            (Some(a), Some(b)) => ensure!(
                                same_plural_forms(a, b),
                                "gettext subcatalog headers disagree on Plural-Forms"
                            ),
                            (None, Some(b)) => {
                                catalog.metadata.insert("Plural-Forms".into(), b.clone());
                            }
                            _ => {}
                        }
                    }
                    if let Some(index) = missing.get(position) {
                        let translated = subset
                            .entries
                            .iter()
                            .find(|e| !e.obsolete && !e.msgid.is_empty())
                            .context("missing translated gettext entry")?;
                        catalog.entries[*index].msgstr = translated.msgstr.clone();
                        catalog.entries[*index].msgstr_plural = translated.msgstr_plural.clone();
                        catalog.entries[*index].flags.retain(|f| f != "fuzzy");
                    }
                }
                if po_has_plural(&catalog)
                    && catalog
                        .metadata
                        .get("Plural-Forms")
                        .is_none_or(|value| po_nplurals(value).is_none_or(|count| count == 0))
                {
                    if let Some(forms) = self.po_default_plural_forms {
                        catalog
                            .metadata
                            .insert("Plural-Forms".into(), forms.to_owned());
                    }
                }
                po_string(&catalog)
            }
            Content::Whole => translations[0].clone(),
            Content::Ranges { source, ranges } => {
                let mut output = source.clone();
                for (range, value) in ranges.iter().zip(translations).rev() {
                    output.replace_range(range.clone(), value);
                }
                output
            }
            Content::Json(source) => {
                let mut value = source.clone();
                replace_json(&mut value, &mut values);
                format!("{}\n", serde_json::to_string_pretty(&value)?)
            }
            Content::Yaml(source) => {
                let mut value = source.clone();
                replace_yaml(&mut value, &mut values);
                serde_yaml::to_string(&value)?
            }
        };
        self.validate(&output)?;
        Ok(output)
    }

    pub fn validate(&self, output: &str) -> Result<()> {
        match self.format.as_str() {
            "md" | "markdown" => {
                let (header, body, nimble) = markdown_parts(&self.original)?;
                let (translated_header, translated_body, translated_nimble) =
                    markdown_parts(output)?;
                ensure!(
                    markdown_structure(body)? == markdown_structure(translated_body)?,
                    "translation changed Markdown structure, code, or markup"
                );
                if !header.is_empty() {
                    ensure!(!translated_header.is_empty(), "frontmatter was dropped");
                    ensure!(nimble == translated_nimble, "frontmatter format changed");
                    if nimble {
                        let mask = |text: &str| -> Result<String> {
                            let mut output = text.to_owned();
                            for range in nimble_ranges(text)?.into_iter().rev() {
                                output.replace_range(range, "\"\"");
                            }
                            Ok(output)
                        };
                        ensure!(
                            mask(header)? == mask(translated_header)?,
                            "NimblePublisher metadata syntax or identifiers changed"
                        );
                    } else {
                        fn frontmatter_body(text: &str) -> &str {
                            &text[text.find('\n').unwrap() + 1..text.rfind("---").unwrap()]
                        }
                        if serde_json::from_str::<Value>(frontmatter_body(header)).is_ok() {
                            serde_json::from_str::<Value>(frontmatter_body(translated_header))
                                .context("JSON frontmatter must remain JSON")?;
                        }
                        let source = crate::config::split_frontmatter(&self.original)?.0;
                        let target = crate::config::split_frontmatter(output)?.0;
                        ensure!(
                            yaml_shape(&source) == yaml_shape(&target),
                            "frontmatter keys or non-string values changed"
                        );
                    }
                }
            }
            "po" | "pot" => validate_po(&self.original, output, true)?,
            "strings" => {
                let source = apple_entries(&self.original)?;
                let target = apple_entries(output)?;
                ensure!(
                    source.keys().eq(target.keys()),
                    "Apple resource keys changed"
                );
                for (key, range) in source {
                    validate_tokens(&self.original[range], &output[target[&key].clone()])?;
                }
            }
            "xml" => {
                let source = roxmltree::Document::parse(&self.original)?;
                let target =
                    roxmltree::Document::parse(output).context("invalid translated XML")?;
                let shape = |doc: &roxmltree::Document<'_>| {
                    doc.descendants()
                        .filter(|n| n.is_element())
                        .map(|n| {
                            (
                                n.ancestors().count(),
                                n.tag_name().namespace().map(str::to_owned),
                                n.tag_name().name().to_owned(),
                                n.attributes()
                                    .map(|a| (a.name().to_owned(), a.value().to_owned()))
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .collect::<Vec<_>>()
                };
                ensure!(
                    shape(&source) == shape(&target),
                    "XML elements or resource attributes changed"
                );
                for (a, b) in source
                    .descendants()
                    .filter(|n| n.is_element())
                    .zip(target.descendants().filter(|n| n.is_element()))
                {
                    if a.attribute("translatable") == Some("false") {
                        ensure!(
                            self.original[a.range()] == output[b.range()],
                            "non-translatable XML value changed"
                        );
                    }
                    if a.tag_name().name() == "string" || a.tag_name().name() == "item" {
                        let text = |node: roxmltree::Node<'_, '_>| {
                            node.descendants()
                                .filter(|n| n.is_text())
                                .filter_map(|n| n.text())
                                .collect::<String>()
                        };
                        validate_tokens(&text(a), &text(b))?;
                    }
                }
                validate_tokens(&self.original, output)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn markdown_structure(text: &str) -> Result<Vec<String>> {
    // Bare URLs and explicit autolinks share their protected destination,
    // including when validating legacy memory.
    let delimited = delimit_urls(text)?;
    let text = delimited.as_str();
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let mut text_ranges = Vec::new();
    let mut code = false;
    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code = true,
            Event::End(TagEnd::CodeBlock) => code = false,
            Event::Text(_) if !code => text_ranges.push(range),
            _ => {}
        }
    }
    let tags = component_tags(text, &text_ranges)?;
    let mut masked = text.to_owned();
    for range in tags.iter().rev() {
        // Attributes are opaque syntax, not Markdown. Punctuation preserves
        // delimiter flanking and byte offsets without introducing new markup.
        masked.replace_range(range.clone(), &"@".repeat(range.len()));
    }

    #[derive(Default)]
    struct Scope<'a> {
        opening: &'a str,
        context: Vec<usize>,
        events: Vec<String>,
        inline: Vec<String>,
        multiline: bool,
    }
    impl Scope<'_> {
        fn boundary(&mut self, event: String) {
            self.inline.sort();
            self.events.append(&mut self.inline);
            self.events.push(event);
        }
        fn finish(mut self) -> Vec<String> {
            self.inline.sort();
            self.events.append(&mut self.inline);
            self.events
        }
    }

    let name = Regex::new(r"^</?\.([A-Za-z_][A-Za-z0-9_.-]*)")?;
    let mut tags = tags.into_iter().peekable();
    let mut scopes = vec![Scope::default()];
    let mut context = Vec::new();
    let mut next_context = 0usize;
    for (event, range) in Parser::new_ext(&masked, options).into_offset_iter() {
        match event {
            Event::Text(_) => {
                while tags.peek().is_some_and(|tag| range.contains(&tag.start)) {
                    let tag = &text[tags.next().unwrap()];
                    if tag.starts_with("</") {
                        ensure!(scopes.len() > 1, "unmatched component closing tag");
                        let scope = scopes.pop().unwrap();
                        ensure!(
                            name.captures(scope.opening).unwrap()[1]
                                == name.captures(tag).unwrap()[1],
                            "mismatched component closing tag"
                        );
                        let movable = scope.context == context && !scope.multiline;
                        let opening = scope.opening;
                        let component =
                            format!("Component({opening:?}, {:?}, {tag:?})", scope.finish());
                        let parent = scopes.last_mut().unwrap();
                        if movable {
                            parent.inline.push(component);
                        } else {
                            parent.boundary(component);
                        }
                    } else if tag.ends_with("/>") {
                        scopes
                            .last_mut()
                            .unwrap()
                            .inline
                            .push(format!("Component({tag:?})"));
                    } else {
                        scopes.push(Scope {
                            opening: tag,
                            context: context.clone(),
                            ..Scope::default()
                        });
                    }
                }
            }
            Event::Code(value) => scopes
                .last_mut()
                .unwrap()
                .inline
                .push(format!("Code({value:?})")),
            other => {
                match &other {
                    Event::Start(_) => {
                        next_context += 1;
                        context.push(next_context);
                    }
                    Event::End(_) => {
                        context.pop();
                    }
                    Event::SoftBreak | Event::HardBreak => {
                        for scope in &mut scopes {
                            scope.multiline = true;
                        }
                    }
                    _ => {}
                }
                // Complete components and code may reorder only within prose.
                // Every Markdown boundary flushes that scope's movable items.
                scopes.last_mut().unwrap().boundary(format!("{other:?}"));
            }
        }
    }
    ensure!(tags.next().is_none(), "component crossed Markdown syntax");
    ensure!(scopes.len() == 1, "unclosed component tag");
    Ok(scopes.pop().unwrap().finish())
}

fn component_tags(body: &str, text_ranges: &[Range<usize>]) -> Result<Vec<Range<usize>>> {
    let mut tags: Vec<Range<usize>> = Vec::new();
    let opening = Regex::new(r"</?\.[A-Za-z_][A-Za-z0-9_.-]*(?:[\s/>]|$)")?;
    for tag in opening.find_iter(body) {
        if !text_ranges.iter().any(|range| range.contains(&tag.start()))
            || tags
                .last()
                .is_some_and(|previous| tag.start() < previous.end)
        {
            continue;
        }
        let mut quote = None;
        let mut escaped = false;
        let mut braces = 0usize;
        for (index, character) in body[tag.start()..].char_indices() {
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == delimiter {
                    quote = None;
                }
                continue;
            }
            match character {
                '\'' | '"' => quote = Some(character),
                '{' => braces += 1,
                '}' => braces = braces.saturating_sub(1),
                '>' if braces == 0 => {
                    tags.push(tag.start()..tag.start() + index + 1);
                    break;
                }
                _ => {}
            }
        }
        ensure!(
            tags.last().is_some_and(|range| range.start == tag.start()),
            "unterminated component tag"
        );
    }
    Ok(tags)
}

fn markdown_parts(text: &str) -> Result<(&str, &str, bool)> {
    if text.starts_with("%{") {
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            if line.trim_end() == "---" {
                ensure!(
                    text[..offset].trim_end().ends_with('}'),
                    "invalid NimblePublisher frontmatter boundary"
                );
                let end = offset + line.len();
                return Ok((&text[..end], &text[end..], true));
            }
            offset += line.len();
        }
        bail!("unterminated NimblePublisher frontmatter");
    }
    let (_, header, body) = crate::config::split_frontmatter(text)?;
    Ok((header, body, false))
}

fn nimble_ranges(header: &str) -> Result<Vec<Range<usize>>> {
    let literal = Regex::new(r#"(?s)"(?:\\.|[^"\\])*""#)?;
    let field = Regex::new(r"([a-zA-Z_][a-zA-Z_0-9]*):\s*$")?;
    let mut ranges = Vec::new();
    for text in literal.find_iter(header) {
        if let Some(key) = field.captures(&header[..text.start()]) {
            if matches!(
                &key[1],
                "title"
                    | "summary"
                    | "description"
                    | "details"
                    | "alt"
                    | "label"
                    | "caption"
                    | "placeholder"
                    | "hero_cta_text"
            ) {
                // Parse literals as data. No Elixir evaluation or model-generated expressions.
                serde_json::from_str::<String>(text.as_str())
                    .context("unsupported NimblePublisher string escape")?;
                ranges.push(text.range());
            }
        }
    }
    Ok(ranges)
}

fn collect_json(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) if !s.trim().is_empty() => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| collect_json(v, out)),
        Value::Object(m) => m.values().for_each(|v| collect_json(v, out)),
        _ => {}
    }
}
fn replace_json(value: &mut Value, values: &mut std::slice::Iter<'_, String>) {
    match value {
        Value::String(s) if !s.trim().is_empty() => *s = values.next().unwrap().clone(),
        Value::Array(a) => a.iter_mut().for_each(|v| replace_json(v, values)),
        Value::Object(m) => m.values_mut().for_each(|v| replace_json(v, values)),
        _ => {}
    }
}
fn collect_yaml(value: &serde_yaml::Value, out: &mut Vec<String>) {
    use serde_yaml::Value as Y;
    match value {
        Y::String(s) if !s.trim().is_empty() => out.push(s.clone()),
        Y::Sequence(a) => a.iter().for_each(|v| collect_yaml(v, out)),
        Y::Mapping(m) => m.values().for_each(|v| collect_yaml(v, out)),
        Y::Tagged(t) => collect_yaml(&t.value, out),
        _ => {}
    }
}
fn replace_yaml(value: &mut serde_yaml::Value, values: &mut std::slice::Iter<'_, String>) {
    use serde_yaml::Value as Y;
    match value {
        Y::String(s) if !s.trim().is_empty() => *s = values.next().unwrap().clone(),
        Y::Sequence(a) => a.iter_mut().for_each(|v| replace_yaml(v, values)),
        Y::Mapping(m) => m.values_mut().for_each(|v| replace_yaml(v, values)),
        Y::Tagged(t) => replace_yaml(&mut t.value, values),
        _ => {}
    }
}
fn yaml_shape(value: &serde_yaml::Value) -> serde_yaml::Value {
    let mut copy = value.clone();
    let mut units = Vec::new();
    collect_yaml(value, &mut units);
    let empty = vec![String::new(); units.len()];
    replace_yaml(&mut copy, &mut empty.iter());
    copy
}

fn apple_entries(text: &str) -> Result<BTreeMap<String, Range<usize>>> {
    // Parse comments and entries together so URLs inside quoted values are not stripped.
    let token =
        Regex::new(r#"(?s)/\*.*?\*/|//[^\n]*|("(?:\\.|[^"\\])*")\s*=\s*("(?:\\.|[^"\\])*")\s*;"#)?;
    let mut end = 0;
    let mut entries = BTreeMap::new();
    for cap in token.captures_iter(text) {
        let full = cap.get(0).unwrap();
        ensure!(
            text[end..full.start()].trim().is_empty(),
            "invalid .strings syntax"
        );
        if let Some(key) = cap.get(1) {
            ensure!(
                entries.insert(key.as_str().into(), full.range()).is_none(),
                "duplicate .strings key"
            );
        }
        end = full.end();
    }
    ensure!(text[end..].trim().is_empty(), "invalid .strings syntax");
    Ok(entries)
}

fn po_units(catalog: &rspolib::POFile, missing: &[usize]) -> Vec<String> {
    let mut subset = catalog.clone();
    missing
        .iter()
        .map(|index| {
            // A complete entry is indivisible, including its context, comments and plurals.
            subset.entries = vec![catalog.entries[*index].clone()];
            po_string(&subset)
        })
        .collect()
}

/// rspolib 0.1.2 panics on some malformed catalogs, such as a repeated
/// msgstr or a msgstr without msgid, through a missing parser transition.
/// Model output must fail validation like any other invalid unit instead.
pub fn parse_po(text: &str) -> Result<rspolib::POFile> {
    std::panic::catch_unwind(|| rspolib::pofile(text))
        .map_err(|_| anyhow::anyhow!("malformed PO catalog"))?
        .map_err(Into::into)
}

fn po_string(catalog: &rspolib::POFile) -> String {
    let mut header = catalog.clone();
    header.entries.clear();
    let mut output = header.to_string();
    for entry in &catalog.entries {
        output.push('\n');
        // rspolib's default wrapping loses comment prefixes on long lines and
        // its whole-file serializer moves obsolete entries to the end.
        output.push_str(&entry.to_string_with_wrapwidth(usize::MAX));
    }
    output
}

fn po_entry_id(entry: &rspolib::POEntry) -> (&Option<String>, &str) {
    (&entry.msgctxt, entry.msgid.as_str())
}

/// Models sometimes return a single-entry unit with neighboring entries or a
/// repeated header block. Keep the one active entry whose msgctxt and msgid
/// match the source unit; with no match, or a repeated match, leave the output
/// unchanged so the entry count check still rejects it. Models also retype a
/// no-break or other Unicode space in the source keys as a plain space; those
/// keys are echoed, never written, so restore the source's exact keys when
/// they differ only in which whitespace character they use. References and
/// comments are source metadata the writer never takes from a reply, and
/// models drop or rewrap long `#:` lists, so restore them on that entry too.
fn po_select_source_entry(source: &str, catalog: &mut rspolib::POFile) {
    let Ok(source) = parse_po(source) else {
        return;
    };
    let mut active = source.entries.iter().filter(|e| !e.obsolete);
    let (Some(wanted), None) = (active.next(), active.next()) else {
        return;
    };
    let spaces = |text: &str| -> String {
        text.chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .collect()
    };
    let key = |e: &rspolib::POEntry| {
        (
            e.msgctxt.as_deref().map(spaces),
            spaces(&e.msgid),
            e.msgid_plural.as_deref().map(spaces),
        )
    };
    for entry in catalog.entries.iter_mut().filter(|e| !e.obsolete) {
        if key(entry) == key(wanted)
            && (entry.msgctxt != wanted.msgctxt
                || entry.msgid != wanted.msgid
                || entry.msgid_plural != wanted.msgid_plural
                || entry.occurrences != wanted.occurrences
                || entry.comment != wanted.comment
                || entry.tcomment != wanted.tcomment)
        {
            entry.msgctxt = wanted.msgctxt.clone();
            entry.msgid = wanted.msgid.clone();
            entry.msgid_plural = wanted.msgid_plural.clone();
            entry.occurrences = wanted.occurrences.clone();
            entry.comment = wanted.comment.clone();
            entry.tcomment = wanted.tcomment.clone();
        }
    }
    let id = po_entry_id(wanted);
    let returned = catalog.entries.iter().filter(|e| !e.obsolete);
    if returned.clone().count() < 2 || returned.filter(|e| po_entry_id(e) == id).count() != 1 {
        return;
    }
    catalog
        .entries
        .retain(|e| e.obsolete || po_entry_id(e) == id);
}

/// Describe a raw unit response that parses with no active entries, using
/// sizes and line counts only, never its text. Distinguishes a header-only
/// reply, an obsoleted (#~) entry, a dropped msgid read as the header, and an
/// empty or comment-only reply.
pub fn po_zero_entry_shape(output: &str) -> Option<String> {
    let catalog = parse_po(output).ok()?;
    if catalog.entries.iter().any(|e| !e.obsolete) {
        return None;
    }
    let lines = |prefix: &str| {
        output
            .lines()
            .filter(|line| line.trim_start().starts_with(prefix))
            .count()
    };
    Some(format!(
        "response shape: {} bytes, {} header fields, {} obsolete entries, {} msgid lines, {} msgstr lines, {} comment lines",
        output.len(),
        catalog.metadata.len(),
        catalog.entries.iter().filter(|e| e.obsolete).count(),
        lines("msgid"),
        lines("msgstr"),
        lines("#"),
    ))
}

fn po_has_plural(catalog: &rspolib::POFile) -> bool {
    catalog
        .entries
        .iter()
        .any(|entry| !entry.obsolete && !entry.msgid.is_empty() && entry.msgid_plural.is_some())
}

fn po_nplurals(forms: &str) -> Option<usize> {
    Regex::new(r"nplurals\s*=\s*(\d+)")
        .unwrap()
        .captures(forms)
        .and_then(|c| c[1].parse::<usize>().ok())
}

fn po_occurrence_paths(occurrences: &[(String, String)]) -> Option<Vec<&str>> {
    if !occurrences
        .iter()
        .all(|(_, line)| line.is_empty() || line.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let mut paths = occurrences
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();
    Some(paths)
}

/// Name what an unparseable reply starts with when its first line is not PO,
/// from that line's leading characters only, never its text.
fn po_reply_start(output: &str) -> Option<&'static str> {
    let line = output
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let keyword = line.split_whitespace().next().unwrap_or_default();
    if line.starts_with(['#', '"'])
        || ["msgctxt", "msgid", "msgid_plural", "msgstr"].contains(&keyword)
        || keyword.starts_with("msgstr[")
    {
        return None;
    }
    Some(if line.starts_with("```") || line.starts_with("~~~") {
        "a Markdown code fence"
    } else if line.starts_with(['{', '[']) {
        "JSON"
    } else if line.starts_with('<') {
        "an XML or HTML tag"
    } else if line.starts_with(char::is_alphabetic) {
        "prose or a label"
    } else {
        "text that is not PO syntax"
    })
}

fn validate_po(source: &str, output: &str, strict_occurrences: bool) -> Result<()> {
    let source = parse_po(source)?;
    let original = source
        .entries
        .iter()
        .filter(|e| !e.obsolete)
        .collect::<Vec<_>>();
    // Hashes and unit numbers mean nothing to the model; name the source msgid
    // so a retry can find the input it got wrong.
    let input = match original.as_slice() {
        [entry] => format!("the reply for the input with msgid {:?}", entry.msgid),
        _ => "the reply".to_owned(),
    };
    let target = match parse_po(output) {
        Ok(target) => target,
        Err(error) => {
            let error = error.context("invalid translated PO catalog");
            let Some(start) = po_reply_start(output) else {
                return Err(error);
            };
            let summary = format!("{error:#}; the reply starts with {start}");
            let feedback = format!(
                "{input} was not PO text: it starts with {start}; return the catalog itself, beginning with its # comments or msgid \"\" header, with no code fence, JSON or commentary around it"
            );
            return Err(ModelFeedback { summary, feedback }.into());
        }
    };
    let translated = target
        .entries
        .iter()
        .filter(|e| !e.obsolete)
        .collect::<Vec<_>>();
    // Diagnose with counts and source msgid hashes only, never translated text.
    if original.len() != translated.len() {
        let hashes = original
            .iter()
            .take(3)
            .map(|e| blake3::hash(e.msgid.as_bytes()).to_hex()[..12].to_owned())
            .collect::<Vec<_>>();
        let matching = translated
            .iter()
            .filter(|t| original.iter().any(|o| po_entry_id(o) == po_entry_id(t)))
            .count();
        let summary = format!(
            "gettext active entry count changed: expected {}, got {} ({matching} matching source msgctxt/msgid; source msgid blake3 {})",
            original.len(),
            translated.len(),
            hashes.join(",")
        );
        let complete = "return that input's complete catalog: its header followed by the entry with the same msgctxt and msgid and a translated msgstr";
        let feedback = match (original.len(), translated.len()) {
            (1, 0) if output.trim().is_empty() => {
                format!("{input} was an empty string; {complete}")
            }
            (1, 0) => {
                format!("{input} had only the catalog header and no message entry; {complete}")
            }
            (1, count) => format!(
                "{input} had {count} message entries; return exactly that one entry with its header"
            ),
            _ => summary.clone(),
        };
        return Err(ModelFeedback { summary, feedback }.into());
    }
    for (index, (source, target)) in original.iter().zip(&translated).enumerate() {
        let occurrences = source.occurrences == target.occurrences
            || (!strict_occurrences
                && po_occurrence_paths(&source.occurrences)
                    .zip(po_occurrence_paths(&target.occurrences))
                    .is_some_and(|(a, b)| a == b));
        for (field, unchanged) in [
            ("msgctxt", source.msgctxt == target.msgctxt),
            ("msgid", source.msgid == target.msgid),
            ("msgid_plural", source.msgid_plural == target.msgid_plural),
            ("comment", source.comment == target.comment),
            ("tcomment", source.tcomment == target.tcomment),
            ("occurrences", occurrences),
        ] {
            ensure!(
                unchanged,
                "gettext entry {} field {field} changed",
                index + 1
            );
        }
    }
    let forms = target
        .metadata
        .get("Plural-Forms")
        .map_or("", String::as_str);
    let nplurals = po_nplurals(forms);
    for entry in target
        .entries
        .iter()
        .filter(|e| !e.obsolete && !e.msgid.is_empty())
    {
        ensure!(
            !entry.flags.iter().any(|f| f == "fuzzy"),
            "gettext translation is fuzzy"
        );
        if let Some(plural) = &entry.msgid_plural {
            let count = nplurals.context("plural catalog requires a Plural-Forms header")?;
            ensure!(count > 0 && entry.msgstr_plural.len() == count, {
                // Header-derived only: say which forms exist and what form 0 covers.
                let forms_hint = match count {
                    0 => "the catalog's Plural-Forms header declares no forms".to_owned(),
                    1 => "this language has one plural form: write only msgstr[0], which is shown for every count and follows msgid_plural, keeping all its tokens".to_owned(),
                    _ => format!("write exactly msgstr[0] to msgstr[{}]", count - 1),
                };
                format!(
                    "gettext plural count mismatch: Plural-Forms requires {count} msgstr[] forms, got {}; {forms_hint}",
                    entry.msgstr_plural.len()
                )
            });
            let singles = plural_singles(forms, count);
            // Name the form and the counts it shows; only the header decides them.
            let covers = |index: usize| {
                let ns = (0..1000)
                    .filter(|&n| eval_plural_expression(forms, count, n) == Some(index))
                    .take(4)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>();
                if ns.is_empty() {
                    format!("msgstr[{index}] follows msgid_plural")
                } else if singles[index] {
                    format!("msgstr[{index}] is shown only for n = {}; it follows msgid, or msgid_plural when it keeps %{{count}}", ns[0])
                } else {
                    let ns = if ns.len() > 3 {
                        format!("{}, …", ns[..3].join(", "))
                    } else {
                        ns.join(", ")
                    };
                    format!("msgstr[{index}] is shown for several counts (n = {ns}), so it follows msgid_plural and keeps all its tokens")
                }
            };
            for (index, value) in entry.msgstr_plural.iter().enumerate() {
                // Like msgfmt -c, a form selected for exactly one n ("one",
                // Arabic "zero" and "two") may omit the count and follow the
                // singular msgid, and only it. Every other form, including
                // form 0 under nplurals=1 or plural=(n > 1), covers several
                // counts and must keep msgid_plural's tokens.
                if singles[index] && !value.contains("%{count}") {
                    validate_tokens(&entry.msgid.replace("%{count}", ""), value)
                } else {
                    validate_tokens(plural, value)
                }
                .with_context(|| covers(index))?;
            }
        } else {
            validate_tokens(
                &entry.msgid,
                entry.msgstr.as_deref().context("missing msgstr")?,
            )?;
        }
    }
    Ok(())
}

// CLDR integer cardinal Plural-Forms fallback when a target PO catalog has no
// usable nplurals header. Existing valid headers stay authoritative.
fn default_plural_forms(locale: &str) -> Option<&'static str> {
    let base = locale
        .trim()
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut parts = base.split(['_', '-']).filter(|part| !part.is_empty());
    let language = parts.next()?;
    let region = parts.find(|part| {
        part.len() == 2 || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
    });
    match (language, region) {
        ("pt", Some("br")) => Some("nplurals=2; plural=(n > 1);"),
        _ => match language {
            "ay" | "bm" | "bo" | "dz" | "id" | "ig" | "ii" | "in" | "ja" | "jbo" | "jv" | "jw"
            | "ka" | "kde" | "kea" | "km" | "ko" | "lkt" | "lo" | "ms" | "my" | "nqo" | "osa"
            | "root" | "sah" | "ses" | "sg" | "su" | "th" | "to" | "ug" | "vi" | "wo" | "yo"
            | "yue" | "zh" => Some("nplurals=1; plural=0;"),
            "af" | "an" | "ast" | "az" | "bg" | "bn" | "ca" | "da" | "de" | "el" | "en" | "eo"
            | "es" | "et" | "eu" | "fi" | "fo" | "fur" | "fy" | "gl" | "ha" | "he" | "hu" | "ia"
            | "it" | "iw" | "kk" | "kl" | "ku" | "ky" | "lb" | "ml" | "mn" | "mr" | "nb" | "ne"
            | "nl" | "nn" | "no" | "or" | "pa" | "ps" | "pt" | "rm" | "sc" | "sd" | "si" | "so"
            | "sq" | "sv" | "sw" | "ta" | "te" | "tk" | "tr" | "ur" | "uz" => {
                Some("nplurals=2; plural=(n != 1);")
            }
            "am" | "as" | "fa" | "fil" | "fr" | "gu" | "hi" | "hy" | "kn" | "ln" | "mg" | "nso"
            | "oc" | "ti" | "tl" | "wa" | "zu" => Some("nplurals=2; plural=(n > 1);"),
            "be" | "bs" | "hr" | "ru" | "sr" | "uk" => Some(
                "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);",
            ),
            "pl" => Some(
                "nplurals=3; plural=(n==1 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);",
            ),
            "cs" | "sk" => Some("nplurals=3; plural=(n==1 ? 0 : n>=2 && n<=4 ? 1 : 2);"),
            "ro" => {
                Some("nplurals=3; plural=(n==1 ? 0 : n==0 || (n%100>=1 && n%100<=19) ? 1 : 2);")
            }
            "lt" => Some(
                "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && (n%100<10 || n%100>=20) ? 1 : 2);",
            ),
            "lv" => Some(
                "nplurals=3; plural=(n%10==0 || (n%100>=11 && n%100<=19) ? 0 : n%10==1 && n%100!=11 ? 1 : 2);",
            ),
            "sl" => Some(
                "nplurals=4; plural=(n%100==1 ? 0 : n%100==2 ? 1 : n%100==3 || n%100==4 ? 2 : 3);",
            ),
            "ga" => Some(
                "nplurals=5; plural=(n==1 ? 0 : n==2 ? 1 : n>=3 && n<=6 ? 2 : n>=7 && n<=10 ? 3 : 4);",
            ),
            "ar" => Some(
                "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);",
            ),
            _ => None,
        },
    }
}

fn eval_plural_expression(forms: &str, count: usize, n: u64) -> Option<usize> {
    let (_, expression) = forms.split_once("plural=")?;
    let expression = expression.split(';').next().unwrap_or_default();
    let mut parser = PluralExpression {
        text: expression.as_bytes(),
        position: 0,
        n,
    };
    let index = parser.ternary()?;
    (parser.finished() && (index as usize) < count).then_some(index as usize)
}

fn same_plural_forms(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let Some(count) = po_nplurals(a).filter(|&count| count > 0 && po_nplurals(b) == Some(count))
    else {
        return false;
    };
    (0..1000).all(|n| {
        eval_plural_expression(a, count, n)
            .zip(eval_plural_expression(b, count, n))
            .is_some_and(|(x, y)| x == y)
    })
}

// Which plural forms the header's C expression selects for exactly one n.
// An unparseable expression marks none, keeping every count required.
fn plural_singles(forms: &str, count: usize) -> Vec<bool> {
    let mut hits = vec![0usize; count];
    for n in 0..1000 {
        match eval_plural_expression(forms, count, n) {
            Some(index) => hits[index] += 1,
            None => return vec![false; count],
        }
    }
    hits.into_iter().map(|hits| hits == 1).collect()
}

struct PluralExpression<'a> {
    text: &'a [u8],
    position: usize,
    n: u64,
}

impl PluralExpression<'_> {
    fn eat(&mut self, token: &str) -> bool {
        while self
            .text
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
        let found = self.text[self.position..].starts_with(token.as_bytes());
        if found {
            self.position += token.len();
        }
        found
    }

    fn finished(&mut self) -> bool {
        self.eat("") && self.position == self.text.len()
    }

    fn ternary(&mut self) -> Option<u64> {
        let condition = self.binary(0)?;
        if !self.eat("?") {
            return Some(condition);
        }
        let then = self.ternary()?;
        if !self.eat(":") {
            return None;
        }
        let otherwise = self.ternary()?;
        Some(if condition != 0 { then } else { otherwise })
    }

    fn binary(&mut self, level: usize) -> Option<u64> {
        const LEVELS: [&[&str]; 6] = [
            &["||"],
            &["&&"],
            &["==", "!="],
            &["<=", ">=", "<", ">"],
            &["+", "-"],
            &["*", "/", "%"],
        ];
        if level == LEVELS.len() {
            return self.unary();
        }
        let mut left = self.binary(level + 1)?;
        'operators: loop {
            for operator in LEVELS[level] {
                if self.eat(operator) {
                    let right = self.binary(level + 1)?;
                    left = match *operator {
                        "||" => u64::from(left != 0 || right != 0),
                        "&&" => u64::from(left != 0 && right != 0),
                        "==" => u64::from(left == right),
                        "!=" => u64::from(left != right),
                        "<=" => u64::from(left <= right),
                        ">=" => u64::from(left >= right),
                        "<" => u64::from(left < right),
                        ">" => u64::from(left > right),
                        "+" => left.checked_add(right)?,
                        "-" => left.checked_sub(right)?,
                        "*" => left.checked_mul(right)?,
                        "/" => left.checked_div(right)?,
                        _ => left.checked_rem(right)?,
                    };
                    continue 'operators;
                }
            }
            return Some(left);
        }
    }

    fn unary(&mut self) -> Option<u64> {
        if self.eat("!") {
            return Some(u64::from(self.unary()? == 0));
        }
        if self.eat("(") {
            let value = self.ternary()?;
            return self.eat(")").then_some(value);
        }
        if self.eat("n") {
            return Some(self.n);
        }
        let start = self.position;
        while self.text.get(self.position).is_some_and(u8::is_ascii_digit) {
            self.position += 1;
        }
        std::str::from_utf8(&self.text[start..self.position])
            .ok()?
            .parse()
            .ok()
    }
}

// "%%" is a literal percent escape, never the start of a conversion such as
// "% o" in "%{share}%% of"; translations must keep it. URLs require at least
// one letter or digit after the scheme so a literal protocol prefix followed
// by sentence punctuation ("https://.", "https://،", "(https://)") is not
// misread as an unexpected URL, and stop at non-ASCII sentence/enclosing
// punctuation ("。", "、", "）", "」", "،", "»") so adjacent CJK/RTL prose
// after closing punctuation is never swallowed into the URL token.
const PROTECTED_TOKENS: &str = r"%%|\{\{[^{}\n]+\}\}|%\{[^{}\n]+\}|\{[^\s{}\x22]+\}|%(?:\d+\$)?[-+#0 ]*(?:\d+|\*)?(?:\.(?:\d+|\*))?(?:ll|l|h)?[@a-zA-Z]|https?://[^\s<>\x22。、「」『』【】〈〉《》〔〕（）［］｛｝，．：；！？«»‘’“”‹›،؛؟۔\p{L}\p{N}]*[\p{L}\p{N}][^\s<>\x22。、「」『』【】〈〉《》〔〕（）［］｛｝，．：；！？«»‘’“”‹›،؛؟۔]*|`+[^`\n]+`+";

// HTML and template component tags, closed or not, and EEx or ERB delimiters.
const MARKUP: &str = r"<%|<[!/?]?[A-Za-z][^<>]*>?";

fn trim_url_token(mut url: &str) -> &str {
    loop {
        if let Some(trimmed) = url.strip_suffix(['.', ',', ';', ':', '!', '?', '\'']) {
            url = trimmed;
            continue;
        }
        if let Some(trimmed) = url.strip_suffix(')') {
            let opens = trimmed.bytes().filter(|&b| b == b'(').count();
            let closes = trimmed.bytes().filter(|&b| b == b')').count();
            if closes < opens {
                break;
            }
            url = trimmed;
            continue;
        }
        if let Some(trimmed) = url.strip_suffix(']') {
            let opens = trimmed.bytes().filter(|&b| b == b'[').count();
            let closes = trimmed.bytes().filter(|&b| b == b']').count();
            if closes < opens {
                break;
            }
            url = trimmed;
            continue;
        }
        break;
    }
    url
}

fn shield_inline_code(source: &str, index: usize) -> (String, Vec<(String, String)>) {
    let mut prefix = format!("{{L10N_CODE_{index}_");
    while source.contains(&prefix) {
        prefix.push('_');
    }
    let ranges = Parser::new(source)
        .into_offset_iter()
        .filter_map(|(event, range)| matches!(event, Event::Code(_)).then_some(range))
        .collect::<Vec<_>>();
    let mut text = source.to_owned();
    let mut codes = Vec::new();
    for (number, range) in ranges.into_iter().enumerate().rev() {
        let marker = format!("{prefix}{number}}}");
        codes.push((marker.clone(), source[range.clone()].to_owned()));
        text.replace_range(range, &marker);
    }
    (text, codes)
}

// Markdown autolinks delimit the destination from attached translated prose.
// Keep these delimiters in the output; removing them would recreate ambiguity.
fn delimit_urls(source: &str) -> Result<String> {
    let mut text_ranges: Vec<Range<usize>> = Vec::new();
    let mut literal_depth = 0;
    for (event, range) in Parser::new_ext(
        source,
        Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_HEADING_ATTRIBUTES,
    )
    .into_offset_iter()
    {
        match event {
            Event::Start(Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. }) => {
                literal_depth += 1;
            }
            Event::End(TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image) => literal_depth -= 1,
            Event::Text(_) if literal_depth == 0 => {
                if let Some(previous) = text_ranges.last_mut().filter(|r| r.end == range.start) {
                    previous.end = range.end;
                } else {
                    text_ranges.push(range);
                }
            }
            _ => {}
        }
    }
    let tags = component_tags(source, &text_ranges)?;
    let tokens = Regex::new(PROTECTED_TOKENS)?;
    let mut output = source.to_owned();
    for range in text_ranges.iter().rev() {
        for token in tokens
            .find_iter(&source[range.clone()])
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let start = range.start + token.start();
            if (token.as_str().starts_with("https://") || token.as_str().starts_with("http://"))
                && !tags.iter().any(|tag| tag.contains(&start))
            {
                let url = trim_url_token(token.as_str());
                output.replace_range(start..start + url.len(), &format!("<{url}>"));
            }
        }
    }
    Ok(output)
}

pub fn validate_tokens(source: &str, output: &str) -> Result<()> {
    ensure!(
        source.trim().is_empty() || !output.trim().is_empty(),
        "nonempty source translated to empty text"
    );
    // Repositories render translations as HTML or templates, so a translation
    // may drop or move a tag of its source but never bring its own. Tags with a
    // scheme are Markdown autolinks, which the URL tokens below cover.
    let markup = Regex::new(MARKUP)?;
    let source_markup = markup
        .find_iter(source)
        .map(|tag| tag.as_str())
        .collect::<Vec<_>>();
    ensure!(
        markup.find_iter(output).all(|tag| {
            source_markup.contains(&tag.as_str())
                || tag.as_str().starts_with("<https://")
                || tag.as_str().starts_with("<http://")
        }),
        "translation added markup or template syntax its source does not have"
    );
    let re = Regex::new(PROTECTED_TOKENS)?;
    let interpolation = Regex::new(r"%\{[^{}\n]+\}$")?;
    let tokens = |text: &str| {
        let mut matches = Vec::new();
        for token in re.find_iter(text) {
            // A percentage followed by a word ("50% of", "25% headroom",
            // "%{peak}% of") is prose, not a space-flag conversion, even with a
            // length modifier. The value is a number or an interpolation.
            let value = text[..token.start()].trim_end_matches([' ', '\t']);
            if token.as_str().starts_with("% ")
                && token.as_str()[1..]
                    .trim_start_matches(' ')
                    .bytes()
                    .all(|c| c.is_ascii_alphabetic())
                && (value
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_digit())
                    || interpolation.is_match(value))
                && text[token.end()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphabetic)
            {
                continue;
            }
            let mut end = token.end();
            let mut text_token = token.as_str();
            if text_token.starts_with("https://") || text_token.starts_with("http://") {
                text_token = trim_url_token(text_token);
                end = token.start() + text_token.len();
            }
            matches.push((token.start()..end, text_token.to_owned()));
        }
        matches
    };
    let expected = tokens(source);
    let mut actual = tokens(output);
    // A whole word after a percentage ("90% a menos", "25% la capacidad") or
    // after a prefix zero-percentage ("%0 olarak", "%0 ile", "%0 değildir") also
    // looks like printf, and so does a one-letter word after an interpolated
    // percentage ("%{threshold}% w okresie"). Only disambiguate values used as
    // prose in the source. If that value also occurs inside another protected
    // token, keep it ambiguous: prose must never stand in for a missing printf
    // argument, code, or URL.
    // The sign must not open the next interpolation ("%{symbol} %{threshold}").
    let percentages = Regex::new(r"([0-9]+(?:[.,][0-9]+)?|%\{[^{}\n]+\})[ \t]*(%)(?:[^{]|$)")?;
    let prefix_percentages = Regex::new(r"%[ \t]*([0-9]+(?:[.,][0-9]+)?)")?;
    let mut prose_percentages = BTreeMap::new();
    for percentage in percentages
        .captures_iter(source)
        .chain(prefix_percentages.captures_iter(source))
    {
        let range = percentage.get(0).unwrap().start()
            ..percentage
                .get(2)
                .map_or(percentage.get(0).unwrap().end(), |sign| sign.end());
        let value = percentage.get(1).unwrap().range();
        let prose = !expected.iter().any(|(token, _)| {
            *token != value && token.start < range.end && range.start < token.end
        });
        let allowed = prose_percentages
            .entry(percentage[1].to_owned())
            .or_insert(true);
        *allowed &= prose;
    }
    for percentage in percentages.captures_iter(output) {
        if prose_percentages.get(&percentage[1]) != Some(&true) {
            continue;
        }
        let percent = percentage.get(2).unwrap().start();
        actual.retain(|(range, token)| {
            !(range.start == percent
                && token.starts_with("% ")
                && token[1..]
                    .trim_start_matches(' ')
                    .bytes()
                    .all(|c| c.is_ascii_alphabetic()))
        });
    }
    for percentage in prefix_percentages.captures_iter(output) {
        if prose_percentages.get(&percentage[1]) != Some(&true) {
            continue;
        }
        let matched = percentage.get(0).unwrap();
        let percent = matched.start();
        if output[..percent]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let after_number = matched.end();
        actual.retain(|(range, token)| {
            let tail = token.get(after_number - percent..);
            !(range.start == percent
                && tail.is_some_and(|rest| {
                    rest.starts_with(' ')
                        && rest
                            .trim_start_matches(' ')
                            .bytes()
                            .all(|c| c.is_ascii_alphabetic())
                }))
        });
    }
    let counts = |tokens: Vec<(Range<usize>, String)>| {
        let mut counts = BTreeMap::new();
        for (_, token) in tokens {
            *counts.entry(token).or_insert(0usize) += 1;
        }
        counts
    };
    let expected = counts(expected);
    let actual = counts(actual);
    let missing: usize = expected
        .iter()
        .map(|(token, count)| count.saturating_sub(*actual.get(token).unwrap_or(&0)))
        .sum();
    let unexpected: usize = actual
        .iter()
        .map(|(token, count)| count.saturating_sub(*expected.get(token).unwrap_or(&0)))
        .sum();
    if expected == actual {
        return Ok(());
    }
    // Name only tokens that come from the source; a token the model invented
    // is untrusted output and is only counted.
    let compare = |token: &String, source: usize, translation: usize| {
        format!("{token:?} (source {source}, translation {translation})")
    };
    let mut hint = format!(
        "translation changed placeholders, code, or URLs ({missing} missing, {unexpected} unexpected protected tokens)"
    );
    let absent = expected
        .iter()
        .filter_map(|(token, &count)| {
            let found = *actual.get(token).unwrap_or(&0);
            (found < count).then(|| compare(token, count, found))
        })
        .collect::<Vec<_>>();
    if !absent.is_empty() {
        hint.push_str(&format!("; missing: {}", absent.join(", ")));
    }
    let repeated = actual
        .iter()
        .filter_map(|(token, &found)| {
            let count = *expected.get(token)?;
            (found > count).then(|| compare(token, count, found))
        })
        .collect::<Vec<_>>();
    if !repeated.is_empty() {
        hint.push_str(&format!(
            "; repeated more often than in the source: {}; use each exactly as often as the source and refer back to it with words",
            repeated.join(", ")
        ));
    }
    let foreign = actual
        .iter()
        .filter(|(token, _)| !expected.contains_key(*token))
        .collect::<Vec<_>>();
    let mut feedback = hint.clone();
    let count: usize = foreign.iter().map(|(_, count)| **count).sum();
    if count > 0 {
        hint.push_str(&format!("; {count} not present in the source: remove them"));
        let named = foreign
            .iter()
            .map(|(token, count)| format!("{token:?} (translation {count})"))
            .collect::<Vec<_>>();
        feedback.push_str(&format!(
            "; {count} not present in the source: {}; remove them",
            named.join(", ")
        ));
    }
    Err(ModelFeedback {
        summary: format!("{hint}; copy source tokens exactly"),
        feedback: format!("{feedback}; copy source tokens exactly"),
    }
    .into())
}

/// A validation failure with model-only detail. Errors and logs show
/// `summary`, which counts invented tokens and hashes source msgids; retry
/// feedback goes back to the model and also names them.
#[derive(Debug)]
struct ModelFeedback {
    summary: String,
    feedback: String,
}

impl std::fmt::Display for ModelFeedback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary)
    }
}

impl std::error::Error for ModelFeedback {}

/// The error as `{:#}` shows it, with mismatches in their model-only form.
pub fn retry_feedback(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(|cause| {
            cause
                .downcast_ref::<ModelFeedback>()
                .map_or_else(|| cause.to_string(), |mismatch| mismatch.feedback.clone())
        })
        .collect::<Vec<_>>()
        .join(": ")
}

/// Append a log-only note, such as a reply's shape, keeping retry feedback.
pub fn with_log_note(error: anyhow::Error, note: &str) -> anyhow::Error {
    ModelFeedback {
        summary: format!("{error:#}; {note}"),
        feedback: retry_feedback(&error),
    }
    .into()
}
