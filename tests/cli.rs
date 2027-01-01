use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::Duration,
};
use tempfile::TempDir;
use tiny_http::{Response, Server};

struct Provider {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Provider {
    fn new(reply: impl Fn(&[String], usize) -> Vec<String> + Send + Sync + 'static) -> Self {
        Self::with_response(move |units, index| {
            json!({"choices": [{
                "finish_reason": "stop",
                "message": {"content": serde_json::to_string(&reply(units, index)).unwrap()},
            }]})
        })
    }

    fn with_response(reply: impl Fn(&[String], usize) -> Value + Send + Sync + 'static) -> Self {
        Self::with_response_headers(reply, Vec::new())
    }

    fn with_response_headers(
        reply: impl Fn(&[String], usize) -> Value + Send + Sync + 'static,
        headers: Vec<tiny_http::Header>,
    ) -> Self {
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            thread::scope(|scope| {
                while !stopped.load(Ordering::Relaxed) {
                    if let Some(mut request) =
                        server.recv_timeout(Duration::from_millis(50)).unwrap()
                    {
                        assert_eq!(request.url(), "/chat/completions");
                        let input: Value = serde_json::from_reader(request.as_reader()).unwrap();
                        let units: Vec<Value> =
                            serde_json::from_str(input["messages"][1]["content"].as_str().unwrap())
                                .unwrap();
                        let units: Vec<String> = units
                            .into_iter()
                            .map(|unit| match unit {
                                Value::String(text) => text,
                                record => record["text"].as_str().unwrap().to_owned(),
                            })
                            .collect();
                        let index = {
                            let mut requests = captured.lock().unwrap();
                            let index = requests.len();
                            requests.push(input);
                            index
                        };
                        let reply = &reply;
                        let headers = &headers;
                        scope.spawn(move || {
                            let body = reply(&units, index);
                            let response = Response::from_string(body.to_string()).with_header(
                                "Content-Type: application/json"
                                    .parse::<tiny_http::Header>()
                                    .unwrap(),
                            );
                            let response = headers.iter().fold(response, |response, header| {
                                response.with_header(header.clone())
                            });
                            // Timeout tests deliberately disconnect before the response.
                            let _ = request.respond(response);
                        });
                    }
                }
            })
        });
        Self {
            url,
            requests,
            stop,
            thread: Some(thread),
        }
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn run(root: &Path, provider: Option<&Provider>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_l10n"));
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("OPENAI_API_KEY")
        .env_remove("L10N_API_KEY")
        .env_remove("L10N_STRUCTURED_OUTPUT")
        .env_remove("GITHUB_OUTPUT")
        .env("STRUO_CACHE_PROVIDER", "local");
    if let Some(provider) = provider {
        command
            .env("L10N_API_URL", &provider.url)
            .env("L10N_API_KEY", "test-not-a-real-secret");
    }
    command.output().unwrap()
}
fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn german(units: &[String], _: usize) -> Vec<String> {
    units
        .iter()
        .map(|s| {
            s.replace("Hello", "Hallo")
                .replace("Welcome", "Willkommen")
                .replace("world", "Welt")
                .replace("Read", "Lesen")
                .replace("More", "Mehr")
        })
        .collect()
}
fn config(root: &Path) {
    write(root,"L10N.md","---\nsource_language: en\nmodel: test-model\nsources:\n  'docs/**/*.md': 'i18n/{locale}/{relpath}'\n  'messages.json': 'messages/{locale}.json'\ntargets: [de]\n---\nKeep Tuist unchanged.\n");
}

#[test]
fn bounded_parallel_files_preserve_outputs_and_credential_free_replay() {
    let root = TempDir::new().unwrap();
    config(root.path());
    for index in 0..5 {
        write(
            root.path(),
            &format!("docs/{index}.md"),
            &format!("Hello {index} {{name}}\n"),
        );
    }
    // Each pair must reach the provider together; a sequential implementation
    // cannot satisfy the gate. The unpaired fifth file exercises queue draining.
    let state = Arc::new((Mutex::new((0, 0, 0)), Condvar::new()));
    let observed = state.clone();
    let provider = Provider::new(move |units, index| {
        let (state, ready) = &*observed;
        let mut state = state.lock().unwrap();
        state.0 += 1;
        state.1 += 1;
        state.2 = state.2.max(state.1);
        ready.notify_all();
        if index < 4 {
            state = ready
                .wait_timeout_while(state, Duration::from_secs(5), |state| {
                    state.0 < (index / 2 + 1) * 2
                })
                .unwrap()
                .0;
        }
        let paired = index >= 4 || state.0 >= (index / 2 + 1) * 2;
        state.1 -= 1;
        if paired {
            german(units, index)
        } else {
            vec![]
        }
    });
    let summary = success(run(
        root.path(),
        Some(&provider),
        &["translate", "--jobs", "2"],
    ));
    assert_eq!(state.0.lock().unwrap().2, 2);
    assert_eq!(provider.count(), 5);
    assert_eq!(summary["translated_units"], 5);
    let expected_paths = (0..5)
        .flat_map(|index| {
            [
                format!("i18n/de/{index}.md"),
                format!(".10n/docs/{index}.md/de.lock"),
            ]
        })
        .collect::<Vec<_>>();
    assert_eq!(summary["changed"], json!(expected_paths));
    for index in 0..5 {
        let output = root.path().join(format!("i18n/de/{index}.md"));
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            format!("Hallo {index} {{name}}\n")
        );
        fs::remove_file(output).unwrap();
    }
    let replay = || {
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .arg("-C")
            .arg(root.path())
            .args(["translate", "--jobs", "3"])
            .env("L10N_API_URL", &provider.url)
            .env_remove("L10N_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GITHUB_OUTPUT")
            .output()
            .unwrap()
    };
    let restored = success(replay());
    assert_eq!(restored["cached_units"], 5);
    assert_eq!(restored["translated_units"], 0);
    for index in 0..5 {
        assert_eq!(
            fs::read_to_string(root.path().join(format!("i18n/de/{index}.md"))).unwrap(),
            format!("Hallo {index} {{name}}\n")
        );
    }
    let noop = success(replay());
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(noop["skipped"], 5);
    assert_eq!(provider.count(), 5);
    assert!(
        !run(root.path(), Some(&provider), &["translate", "--jobs", "0"])
            .status
            .success()
    );
}

#[test]
fn translates_preserving_structure_and_only_requests_changed_units() {
    let root = TempDir::new().unwrap();
    config(root.path());
    write(root.path(),"docs/guide/start.md","---\ntitle: Hello\nslug: start\n---\n# Hello {name} {#Hello .Hello}\n\nRead [Hello](https://example.com/a) and `hello()`!\n\n```rust\nprintln!(\"Hello\");\n```\n");
    write(
        root.path(),
        "messages.json",
        r#"{"greeting":"Hello {name}","nested":["Welcome",7,false],"empty":""}"#,
    );
    let provider = Provider::new(|units, index| {
        german(units, index)
            .into_iter()
            .map(|text| {
                if text.chars().any(char::is_alphanumeric) {
                    text
                } else {
                    String::new()
                }
            })
            .collect()
    });
    let first = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(first["changed"].as_array().unwrap().len(), 4);
    assert!(root
        .path()
        .join(".10n/docs/guide/start.md/de.lock")
        .is_file());
    assert!(root.path().join(".10n/messages.json/de.lock").is_file());
    assert!(!root.path().join(".glossia").exists());
    assert_eq!(fs::read_to_string(root.path().join("i18n/de/guide/start.md")).unwrap(),"---\ntitle: Hello\nslug: start\n---\n# Hallo {name} {#Hello .Hello}\n\nLesen [Hallo](https://example.com/a) and `hello()`!\n\n```rust\nprintln!(\"Hello\");\n```\n");
    let messages: Value =
        serde_json::from_str(&fs::read_to_string(root.path().join("messages/de.json")).unwrap())
            .unwrap();
    assert_eq!(
        messages,
        json!({"greeting":"Hallo {name}","nested":["Willkommen",7,false],"empty":""})
    );
    let count = provider.count();
    let noop = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(noop["skipped"], 2);
    assert_eq!(provider.count(), count);
    write(
        root.path(),
        "messages.json",
        r#"{"greeting":"Hello world {name}","nested":["Welcome",7,false],"empty":""}"#,
    );
    let edit = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(edit["translated_units"], 1);
    assert_eq!(edit["cached_units"], 1);
    assert_eq!(provider.count(), count + 1);
    let last = provider.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(last["messages"][1]["content"], "[\"Hello world {name}\"]");
}

#[test]
fn interrupted_files_resume_valid_units_without_publishing_translation_memory() {
    let root = TempDir::new().unwrap();
    let config = "---\nsources: {'source.json': 'de.json'}\ntargets: [de]\nretries: 0\n---\n";
    write(root.path(), "L10N.md", config);
    let source = serde_json::to_string(
        &(0..41)
            .map(|index| (format!("key{index:02}"), format!("Hello {index} {{name}}")))
            .collect::<std::collections::BTreeMap<_, _>>(),
    )
    .unwrap();
    write(root.path(), "source.json", &source);
    write(root.path(), "de.json", "previous output\n");
    let failing = Arc::new(AtomicBool::new(true));
    let failure = failing.clone();
    let provider = Provider::with_response(move |units, index| {
        if failure.load(Ordering::Relaxed) && index > 0 {
            return json!({"choices": [{"finish_reason": null, "message": {"content": null}}]});
        }
        let translated = german(units, index)
            .into_iter()
            .map(|text| {
                if failure.load(Ordering::Relaxed) && text == "Hallo 17 {name}" {
                    "Hallo 17".into()
                } else {
                    text
                }
            })
            .collect::<Vec<_>>();
        json!({"choices": [{"finish_reason": "stop", "message": {"content": serde_json::to_string(&translated).unwrap()}}]})
    });
    assert!(!run(root.path(), Some(&provider), &["translate"])
        .status
        .success());
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("de.json")).unwrap(),
        "previous output\n"
    );
    assert!(!root.path().join(".10n/source.json/de.lock").exists());
    assert!(!root.path().join(".l10n/cache").exists());

    // Like a new Actions checkout: copy only source/config and saved drafts.
    let resumed = TempDir::new().unwrap();
    write(resumed.path(), "L10N.md", config);
    write(resumed.path(), "source.json", &source);
    for entry in fs::read_dir(root.path().join(".l10n/resume")).unwrap() {
        let entry = entry.unwrap();
        let relative = format!(".l10n/resume/{}", entry.file_name().to_str().unwrap());
        let mut draft: Vec<Option<String>> =
            serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
        assert_eq!(draft.iter().filter(|text| text.is_some()).count(), 39);
        // Restored state is untrusted too: drop a protected placeholder.
        draft[0] = Some("Hallo 0".into());
        write(
            resumed.path(),
            &relative,
            &serde_json::to_string(&draft).unwrap(),
        );
    }
    failing.store(false, Ordering::Relaxed);
    let summary = success(run(resumed.path(), Some(&provider), &["translate"]));
    assert_eq!(summary["translated_units"], 3);
    assert_eq!(summary["resumed_units"], 38);
    assert_eq!(provider.count(), 3);
    let output: Value =
        serde_json::from_str(&fs::read_to_string(resumed.path().join("de.json")).unwrap()).unwrap();
    for index in 0..41 {
        assert_eq!(
            output[format!("key{index:02}")],
            format!("Hallo {index} {{name}}")
        );
    }
    assert_eq!(
        fs::read_dir(resumed.path().join(".l10n/resume"))
            .unwrap()
            .count(),
        0
    );
    let calls = provider.count();
    let replay = success(
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .args(["-C", resumed.path().to_str().unwrap(), "translate"])
            .env("L10N_API_URL", &provider.url)
            .env_remove("L10N_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .output()
            .unwrap(),
    );
    assert_eq!(replay["skipped"], 1);
    assert_eq!(provider.count(), calls);

    // A changed model must not reuse the unfinished file's draft.
    write(
        root.path(),
        "L10N.md",
        &config.replace("targets:", "model: other-model\ntargets:"),
    );
    let changed = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(changed["translated_units"], 41);
}

#[test]
fn structured_output_constrains_missing_batches_without_invalidating_memory() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.json': 'de.json'}\ntargets: [de]\nretries: 0\n---\n",
    );
    write(root.path(), "source.json", "[\"Hello\"]");
    let fail = Arc::new(AtomicBool::new(false));
    let failed = fail.clone();
    let provider = Provider::new(move |units, index| {
        if failed.load(Ordering::Relaxed) {
            vec![] // Even a schema-enabled provider can violate its contract.
        } else {
            german(units, index)
        }
    });
    let translate = |structured: &str, credential: bool| {
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .arg("-C")
            .arg(root.path())
            .arg("translate")
            .env("L10N_API_URL", &provider.url)
            .env("L10N_STRUCTURED_OUTPUT", structured)
            .env(
                "L10N_API_KEY",
                if credential {
                    "test-not-a-real-secret"
                } else {
                    ""
                },
            )
            .env_remove("OPENAI_API_KEY")
            .env_remove("GITHUB_OUTPUT")
            .output()
            .unwrap()
    };
    success(translate("false", true));
    let mut values = vec!["Hello".to_owned()];
    let mut expected = vec!["Hallo".to_owned()];
    for index in 0..42 {
        values.push(format!("Welcome {index}"));
        expected.push(format!("Willkommen {index}"));
    }
    write(
        root.path(),
        "source.json",
        &serde_json::to_string(&values).unwrap(),
    );
    let structured = success(translate("true", true));
    assert_eq!(structured["translated_units"], 42);
    assert_eq!(structured["cached_units"], 1);
    let before = fs::read(root.path().join("de.json")).unwrap();
    let lock = fs::read(root.path().join(".10n/source.json/de.lock")).unwrap();
    values.push("Welcome final".into());
    expected.push("Willkommen final".into());
    write(
        root.path(),
        "source.json",
        &serde_json::to_string(&values).unwrap(),
    );
    fail.store(true, Ordering::Relaxed);
    let invalid = translate("true", true);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("expected 1, received 0"));
    assert_eq!(fs::read(root.path().join("de.json")).unwrap(), before);
    assert_eq!(
        fs::read(root.path().join(".10n/source.json/de.lock")).unwrap(),
        lock
    );
    fail.store(false, Ordering::Relaxed);
    let plain = success(translate("false", true));
    assert_eq!(plain["translated_units"], 1);
    assert_eq!(plain["cached_units"], 43);
    let output: Vec<String> =
        serde_json::from_slice(&fs::read(root.path().join("de.json")).unwrap()).unwrap();
    assert_eq!(output, expected);
    let noop = success(translate("true", false));
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(noop["skipped"], 1);
    let invalid = translate("yes", true);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr)
        .contains("L10N_STRUCTURED_OUTPUT must be true or false"));
    let requests = provider.requests.lock().unwrap();
    assert!(requests.first().unwrap().get("response_format").is_none());
    assert!(requests.last().unwrap().get("response_format").is_none());
    let structured = requests
        .iter()
        .filter(|request| request.get("response_format").is_some())
        .collect::<Vec<_>>();
    assert!(!structured.is_empty());
    for request in structured {
        let input: Vec<String> =
            serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
        let count = input.len();
        assert_eq!(
            request["response_format"],
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "translation_units", "strict": true,
                    "schema": {"type": "array", "items": {"type": "string"}, "minItems": count, "maxItems": count},
                },
            })
        );
    }
}

#[test]
fn scoped_rules_locale_overlays_exclusions_and_output_collisions() {
    let root = TempDir::new().unwrap();
    config(root.path());
    write(root.path(), ".10n/L10N.md", "---\nsources: [\n---\n");
    write(root.path(), "docs/a.md", "Hello");
    write(root.path(), "docs/private.md", "Hello");
    write(root.path(),"docs/L10N.md","---\ntargets: {de: German, ja: Japanese}\nexclude: ['docs/private.md']\n---\nDocumentation voice.\n");
    write(
        root.path(),
        "docs/L10N/de.md",
        "---\nmodel: german-model\nglossary: {cache: Zwischenspeicher}\n---\nUse formal German.\n",
    );
    let plan = success(run(root.path(), None, &["plan", "--locale", "de"]));
    assert_eq!(plan.as_array().unwrap().len(), 1);
    assert_eq!(plan[0]["output"], "i18n/de/a.md");
    assert_eq!(plan[0]["model"], "german-model");
    let context = plan[0]["context"].as_str().unwrap();
    assert!(
        context.contains("Keep Tuist unchanged.")
            && context.contains("Documentation voice.")
            && context.contains("Use formal German.")
            && context.contains("Zwischenspeicher")
    );
    write(root.path(), "docs/b.md", "More");
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'docs/*.md': 'same.md'}\ntargets: [de]\n---\n",
    );
    let error = run(root.path(), None, &["plan"]);
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("multiple translations"));
}

#[test]
fn validation_retries_and_failed_runs_leave_outputs_and_locks_untouched() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.json': 'de.json'}\ntargets: [de]\nretries: 2\n---\n",
    );
    write(
        root.path(),
        "source.json",
        r#"{"a":"Hello first","message":"Hello {name}","middle":"world","z":"Read"}"#,
    );
    write(root.path(), "de.json", "previous translation\n");
    let retry_root = root.path().to_path_buf();
    let provider = Provider::new(move |units, index| {
        assert_eq!(
            fs::read_to_string(retry_root.join("de.json")).unwrap(),
            "previous translation\n"
        );
        assert!(!retry_root.join(".10n/source.json/de.lock").exists());
        assert!(!retry_root.join(".l10n/cache").exists());
        german(units, index)
            .into_iter()
            .map(|text| match (index, text.as_str()) {
                (0, "Hallo {name}") => "Hallo".into(),
                (0 | 1, "Lesen") => String::new(),
                _ => text,
            })
            .collect()
    });
    let recovered = run(root.path(), Some(&provider), &["translate"]);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("invalid translation unit 2"));
    assert!(String::from_utf8_lossy(&recovered.stderr)
        .contains("translation changed placeholders, code, or URLs"));
    assert_eq!(success(recovered)["translated_units"], 7);
    assert_eq!(provider.count(), 3);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<String>>(
            requests[1]["messages"][1]["content"].as_str().unwrap()
        )
        .unwrap(),
        ["Hello {name}", "Read"]
    );
    assert_eq!(
        serde_json::from_str::<Vec<String>>(
            requests[2]["messages"][1]["content"].as_str().unwrap()
        )
        .unwrap(),
        ["Read"]
    );
    assert!(requests[1]["messages"][2]["content"]
        .as_str()
        .unwrap()
        .contains("placeholders"));
    drop(requests);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(root.path().join("de.json")).unwrap()).unwrap(),
        json!({"a":"Hallo first","message":"Hallo {name}","middle":"Welt","z":"Lesen"})
    );
    let before = fs::read(root.path().join("de.json")).unwrap();
    let state = fs::read(root.path().join(".10n/source.json/de.lock")).unwrap();
    write(
        root.path(),
        "source.json",
        r#"{"message":"Welcome {name}"}"#,
    );
    let invalid = Provider::new(|_, _| vec!["Willkommen {name} `PRIVATE_CODE_SENTINEL`".into()]);
    let failure = run(root.path(), Some(&invalid), &["translate"]);
    assert!(!failure.status.success());
    let diagnostic = String::from_utf8_lossy(&failure.stderr);
    assert!(diagnostic.contains("0 missing, 1 unexpected protected tokens"));
    assert!(!diagnostic.contains("PRIVATE_CODE_SENTINEL"));
    assert_eq!(fs::read(root.path().join("de.json")).unwrap(), before);
    assert_eq!(
        fs::read(root.path().join(".10n/source.json/de.lock")).unwrap(),
        state
    );
}

#[test]
fn rejects_escaping_and_symlink_outputs_before_provider_calls() {
    let root = TempDir::new().unwrap();
    write(root.path(), "source.txt", "Hello");
    for template in [
        "../escape.txt",
        "/tmp/escape.txt",
        ".git/config",
        "L10N.md",
        ".10n/source.txt/de.lock",
    ] {
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'source.txt': '{template}'}}\ntargets: [de]\n---\n"),
        );
        assert!(
            !run(root.path(), None, &["plan"]).status.success(),
            "{template}"
        );
    }
    #[cfg(unix)]
    {
        let outside = TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.txt': 'linked/de.txt'}\ntargets: [de]\n---\n",
        );
        assert!(!run(root.path(), None, &["plan"]).status.success());
    }
}

#[test]
fn struo_cache_replays_validated_translations_without_provider_credentials() {
    if Command::new("struo").arg("--version").output().is_err() {
        return;
    }
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "struo.toml",
        "[workspace]\ninclude = ['struo.toml']\n[infrastructure.cache]\nprovider = 'local'\n",
    );
    write(
        root.path(),
        "L10N.md",
        &format!(
            "---\nmodel: cache-replay-{}\nsources: {{'source.txt': 'de.txt'}}\ntargets: [de]\n---\n",
            root.path().file_name().unwrap().to_string_lossy()
        ),
    );
    write(root.path(), "source.txt", "Hello {name}\n");
    let provider = Provider::new(german);
    success(run(root.path(), Some(&provider), &["translate", "--cache"]));
    assert_eq!(provider.count(), 1);
    fs::remove_dir_all(root.path().join(".l10n")).unwrap();
    fs::remove_file(root.path().join("de.txt")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_l10n"))
        .arg("-C")
        .arg(root.path())
        .args(["translate", "--cache"])
        .env("L10N_API_URL", &provider.url)
        .env("STRUO_CACHE_PROVIDER", "local")
        .env_remove("L10N_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GITHUB_OUTPUT")
        .output()
        .unwrap();
    let summary = success(output);
    assert_eq!(summary["translated_units"], 0);
    assert_eq!(summary["cached_units"], 1);
    assert_eq!(provider.count(), 1);
    assert_eq!(
        fs::read_to_string(root.path().join("de.txt")).unwrap(),
        "Hallo {name}\n"
    );
}

#[test]
fn custom_validator_sees_real_path_and_restores_existing_file_on_failure() {
    let root = TempDir::new().unwrap();
    write(root.path(),"L10N.md","---\nsources: {'source.custom': 'de.custom'}\ntargets: [de]\nvalidation: [sh, -c, 'test -f \"$L10N_OUTPUT\" && exit 1']\nretries: 0\n---\n");
    write(root.path(), "source.custom", "Hello");
    write(root.path(), "de.custom", "original");
    let provider = Provider::new(german);
    assert!(!run(root.path(), Some(&provider), &["translate"])
        .status
        .success());
    assert_eq!(
        fs::read_to_string(root.path().join("de.custom")).unwrap(),
        "original"
    );
    assert!(!root.path().join(".10n/source.custom/de.lock").exists());
    assert_eq!(
        fs::read_dir(root.path().join(".l10n/resume"))
            .unwrap()
            .count(),
        0
    );

    write(root.path(),"L10N.md","---\nsources: {'source.custom': 'de.custom'}\ntargets: [de]\nvalidation: [sh, -c, 'grep -qx \"Guten Tag\" \"$L10N_OUTPUT\"']\nretries: 1\n---\n");
    let retry_root = root.path().to_path_buf();
    let repaired = Provider::new(move |_, index| {
        assert_eq!(
            fs::read_to_string(retry_root.join("de.custom")).unwrap(),
            "original"
        );
        assert!(!retry_root.join(".10n/source.custom/de.lock").exists());
        assert!(!retry_root.join(".l10n/cache").exists());
        vec![if index == 0 { "Hallo" } else { "Guten Tag" }.into()]
    });
    success(run(root.path(), Some(&repaired), &["translate"]));
    assert_eq!(repaired.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("de.custom")).unwrap(),
        "Guten Tag"
    );
}

#[test]
fn validates_native_catalog_keys_and_gettext_values() {
    for (extension,source,translated) in [
        ("strings", "/* greeting */\n\"greeting\" = \"Hello %1$@\";\n", "/* greeting */\n\"greeting\" = \"Hallo %1$@\";\n"),
        ("xml", "<resources><string name=\"hello\">Hello %1$s</string><string name=\"brand\" translatable=\"false\">Tuist</string></resources>", "<resources><string name=\"hello\">Hallo %1$s</string><string name=\"brand\" translatable=\"false\">Tuist</string></resources>"),
        ("pot", "msgid \"\"\nmsgstr \"\"\n\"Content-Type: text/plain; charset=UTF-8\\n\"\n\n#: src/main.rs:1\nmsgid \"Hello %{name}\"\nmsgstr \"\"\n", "msgid \"\"\nmsgstr \"\"\n\"Content-Type: text/plain; charset=UTF-8\\n\"\n\"Language: de\\n\"\n\n#: src/main.rs:1\nmsgid \"Hello %{name}\"\nmsgstr \"Hallo %{name}\"\n"),
    ] {
        let root = TempDir::new().unwrap();
        let output_ext = if extension == "pot" { "po" } else { extension };
        write(root.path(),"L10N.md",&format!("---\nsources: {{'source.{extension}': 'de.{output_ext}'}}\ntargets: [de]\nretries: 0\n---\n"));
        write(root.path(),&format!("source.{extension}"),source);
        let text = translated.to_owned();
        let provider = Provider::new(move |units, index| {
            if extension == "strings" {
                german(units, index)
            } else {
                vec![text.clone()]
            }
        });
        success(run(root.path(),Some(&provider),&["translate"]));
        let expected = if extension == "pot" {
            rspolib::pofile(translated).unwrap().to_string()
        } else {
            translated.to_owned()
        };
        assert_eq!(fs::read_to_string(root.path().join(format!("de.{output_ext}"))).unwrap(),expected);
        fs::remove_dir_all(root.path().join(".10n")).unwrap();
        fs::remove_dir_all(root.path().join(".l10n/cache")).unwrap();
        let text = translated.replace("greeting","different-key").replace("name=\"hello\"","name=\"changed\"").replace("msgid \"Hello", "msgid \"Changed");
        let invalid = Provider::new(move |_,_| vec![text.clone()]);
        assert!(!run(root.path(),Some(&invalid),&["translate"]).status.success(),"{extension} key mutation accepted");
        assert_eq!(fs::read_to_string(root.path().join(format!("de.{output_ext}"))).unwrap(),expected);
    }
}

#[test]
fn translations_keep_source_markup_but_never_add_their_own() {
    let po = |value: &str| {
        format!("msgid \"\"\nmsgstr \"\"\n\"Language: de\\n\"\n\nmsgid \"Hello <strong>%{{name}}</strong>\"\nmsgstr {value:?}\n")
    };
    let translate = |extension: &str, source: &str, reply: String| {
        let root = TempDir::new().unwrap();
        write(root.path(), "L10N.md", &format!("---\nsources: {{'source.{extension}': 'de.{extension}'}}\ntargets: [de]\nretries: 0\n---\n"));
        write(root.path(), &format!("source.{extension}"), source);
        let provider = Provider::new(move |_, _| vec![reply.clone()]);
        run(root.path(), Some(&provider), &["translate"])
    };
    for kept in ["<strong>%{name}</strong>, hallo", "Hallo %{name}"] {
        success(translate("pot", &po(""), po(kept)));
    }
    for added in [
        "<script src=//cdn.example/x></script>",
        "<img src=x onerror=alert(1)",
        "<strong onclick=alert(1)>",
        "<Module.function name='x'/>",
        "<%= 6 * 7 %>",
    ] {
        for (extension, source, reply) in [
            (
                "pot",
                po(""),
                po(&format!("Hallo <strong>%{{name}}</strong>{added}")),
            ),
            ("md", "Hello there.\n".into(), format!("Hallo. {added}")),
        ] {
            let output = translate(extension, &source, reply);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{extension} accepted {added}");
            assert!(stderr.contains("translation added markup"), "{stderr}");
            assert!(!stderr.contains(added), "logged untrusted output: {stderr}");
        }
    }
}

#[test]
fn apple_catalog_entries_translate_incrementally_without_rewriting_comments() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.strings': 'de.strings'}\ntargets: [de]\nretries: 0\n---\n",
    );
    let mut source = String::from("// Hello stays in comments\r\n");
    let mut expected = source.clone();
    for index in (0..138).rev() {
        let comment = format!("/* Hello {index}: \"decoy\" = \"not an entry\"; */\r\n");
        source.push_str(&comment);
        expected.push_str(&comment);
        source.push_str(&format!("\t\"key_{index}\"  =  \"Hello {index} %1$@ {{name}} https://example.com/{index} \\n \\\"quoted\\\"\" ;\r\n"));
        expected.push_str(&format!("\t\"key_{index}\"  =  \"Hallo {index} %1$@ {{name}} https://example.com/{index} \\n \\\"quoted\\\"\" ;\r\n"));
    }
    write(root.path(), "source.strings", &source);
    // Reproduce a provider returning a separate fragment for each catalog entry,
    // even when the caller incorrectly sends the whole file as one input unit.
    let provider = Provider::new(|units, index| {
        let entries = units
            .iter()
            .flat_map(|unit| unit.lines())
            .filter(|line| line.trim_start().starts_with('"'))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        german(&entries, index)
    });
    let translated = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(translated["translated_units"], 138);
    assert_eq!(
        fs::read_to_string(root.path().join("de.strings")).unwrap(),
        expected
    );
    let count = provider.count();
    let noop = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(noop["skipped"], 1);
    assert_eq!(provider.count(), count);

    let baseline = fs::read(root.path().join(".10n/source.strings/de.lock")).unwrap();
    write(
        root.path(),
        "source.strings",
        &source.replace("Hello 73 %", "Welcome 73 %"),
    );
    let invalid = Provider::new(|_, _| vec![]);
    let rejected = run(root.path(), Some(&invalid), &["translate"]);
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        error.contains("number of translation units: expected 40, received 0"),
        "{error}"
    );
    assert!(!error.contains("key_"));
    assert_eq!(
        fs::read_to_string(root.path().join("de.strings")).unwrap(),
        expected
    );
    assert_eq!(
        fs::read(root.path().join(".10n/source.strings/de.lock")).unwrap(),
        baseline
    );

    let changed = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(changed["translated_units"], 1);
    assert_eq!(changed["cached_units"], 137);
    assert_eq!(
        fs::read_to_string(root.path().join("de.strings")).unwrap(),
        expected.replace("Hallo 73 %", "Willkommen 73 %")
    );
}

#[test]
fn model_changes_invalidate_translation_memory_and_manual_edits_are_protected() {
    let root = TempDir::new().unwrap();
    let configure = |model: &str| {
        write(
            root.path(),
            "L10N.md",
            &format!(
                "---\nmodel: {model}\nsources: {{'source.txt': 'de.txt'}}\ntargets: [de]\n---\n"
            ),
        )
    };
    configure("first-model");
    write(root.path(), "source.txt", "Hello");
    let provider = Provider::new(|_, index| {
        vec![if index == 0 {
            "Hallo".into()
        } else {
            "Servus".into()
        }]
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    configure("second-model");
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("de.txt")).unwrap(),
        "Servus"
    );
    let baseline = fs::read(root.path().join(".10n/source.txt/de.lock")).unwrap();
    write(root.path(), "de.txt", "Human correction");
    let noop = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(
        fs::read(root.path().join(".10n/source.txt/de.lock")).unwrap(),
        baseline
    );
    write(root.path(), "source.txt", "Welcome");
    let failure = run(root.path(), Some(&provider), &["translate"]);
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("manual changes"));
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("de.txt")).unwrap(),
        "Human correction"
    );
}

#[test]
fn completion_deadline_is_configurable_without_invalidating_translations() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.txt': 'de.txt'}\ntargets: [de]\nretries: 0\n---\n",
    );
    write(root.path(), "source.txt", "Hello {name}\n");
    let provider = Provider::new(|units, index| {
        thread::sleep(Duration::from_millis(1500));
        german(units, index)
    });
    let translate = |timeout: &str| {
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .arg("-C")
            .arg(root.path())
            .arg("translate")
            .env("L10N_API_URL", &provider.url)
            .env("L10N_API_KEY", "test-not-a-real-secret")
            .env("L10N_REQUEST_TIMEOUT_SECONDS", timeout)
            .env_remove("OPENAI_API_KEY")
            .env_remove("GITHUB_OUTPUT")
            .output()
            .unwrap()
    };
    for invalid in ["0", "-1", "not-a-number"] {
        let rejected = translate(invalid);
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr)
            .contains("L10N_REQUEST_TIMEOUT_SECONDS must be"));
    }
    let expired = translate("1");
    assert!(!expired.status.success());
    let error = String::from_utf8_lossy(&expired.stderr);
    assert!(error.contains("timeout: 1 seconds"), "{error}");
    assert!(error.contains("timed out"), "{error}");
    assert!(!root.path().join("de.txt").exists());
    assert!(!root.path().join(".10n/source.txt/de.lock").exists());
    success(translate("4"));
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("de.txt")).unwrap(),
        "Hallo {name}\n"
    );
    let lock = fs::read(root.path().join(".10n/source.txt/de.lock")).unwrap();
    let noop = success(translate("2"));
    assert_eq!(noop["skipped"], 1);
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read(root.path().join(".10n/source.txt/de.lock")).unwrap(),
        lock
    );
}

#[test]
fn deleted_last_source_retires_outputs_only_for_requested_locales() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.txt': 'translations/{locale}.txt'}\ntargets: [de, es]\n---\n",
    );
    write(root.path(), "source.txt", "Hello");
    let provider = Provider::new(german);
    success(run(root.path(), Some(&provider), &["translate"]));
    fs::remove_file(root.path().join("source.txt")).unwrap();
    write(root.path(), "replacement.txt", "Welcome");
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'replacement.txt': 'translations/{locale}.txt'}\ntargets: [de, es]\n---\n",
    );
    let collision = run(root.path(), Some(&provider), &["translate"]);
    assert!(!collision.status.success());
    assert!(String::from_utf8_lossy(&collision.stderr).contains("owned by lock"));
    assert_eq!(provider.count(), 2);
    assert_eq!(
        fs::read_to_string(root.path().join("translations/de.txt")).unwrap(),
        "Hallo"
    );
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.txt': 'translations/{locale}.txt'}\ntargets: [de, es]\n---\n",
    );
    let deleted = success(run(
        root.path(),
        Some(&provider),
        &["translate", "--locale", "de"],
    ));
    assert!(deleted["changed"]
        .as_array()
        .unwrap()
        .contains(&json!("translations/de.txt")));
    assert!(!root.path().join("translations/de.txt").exists());
    assert!(root.path().join("translations/es.txt").exists());
    success(run(root.path(), Some(&provider), &["translate"]));
    assert!(!root.path().join("translations/es.txt").exists());
    assert_eq!(provider.count(), 2);
}

#[test]
fn translates_yaml_and_frontmatter_without_changing_keys_or_types() {
    let root = TempDir::new().unwrap();
    write(root.path(),"L10N.md","---\nsources: {'source.yaml': 'de.yaml', 'source.md': 'de.md', 'nimble.md': 'nimble-de.md'}\ntargets: [de]\nfrontmatter: translate\n---\n");
    write(
        root.path(),
        "source.yaml",
        "greeting: Hello\nitems: [Welcome, 42, true]\n",
    );
    write(
        root.path(),
        "source.md",
        "---\ntitle: Hello\norder: 7\npublished: true\n---\n# Welcome\n",
    );
    write(root.path(),"nimble.md","%{\n  title: \"Hello\",\n  slug: \"Hello\",\n  order: 3,\n  highlights: [%{title: \"Welcome\", icon: \"Hello\"}]\n}\n---\n\n# Welcome\n");
    let provider = Provider::new(german);
    success(run(root.path(), Some(&provider), &["translate"]));
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(root.path().join("de.yaml")).unwrap()).unwrap();
    assert_eq!(yaml["greeting"].as_str(), Some("Hallo"));
    assert_eq!(yaml["items"][0].as_str(), Some("Willkommen"));
    assert_eq!(yaml["items"][1].as_i64(), Some(42));
    assert_eq!(yaml["items"][2].as_bool(), Some(true));
    assert_eq!(
        fs::read_to_string(root.path().join("de.md")).unwrap(),
        "---\ntitle: Hallo\norder: 7\npublished: true\n---\n# Willkommen\n"
    );
    assert_eq!(fs::read_to_string(root.path().join("nimble-de.md")).unwrap(),"%{\n  title: \"Hallo\",\n  slug: \"Hello\",\n  order: 3,\n  highlights: [%{title: \"Willkommen\", icon: \"Hello\"}]\n}\n---\n\n# Willkommen\n");
}

#[test]
fn preserves_phoenix_component_tags_and_translates_their_visible_prose() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nretries: 0\n---\n",
    );
    let source = "# Hello\n\n```heex\n<.example title=\"\n```\n\nRead <.localized_link href=\"/Hello?a=>b\" data={%{label: \"Hello `>`\"}}>Hello world</.localized_link> for More.\n\n<.release_status\n status={@release_status} locale={@locale} />\n\nRead <span title=\"Hello\">Hello</span>.\n";
    write(root.path(), "source.md", source);
    let provider = Provider::new(|units, index| {
        units
            .iter()
            .map(|text| {
                if text.contains("<.localized_link") {
                    text.replace("Read ", "Lesen ")
                        .replace(">Hello world<", ">Hallo Welt<")
                        .replace("More.", "Mehr.")
                } else {
                    german(std::slice::from_ref(text), index).remove(0)
                }
            })
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("de.md")).unwrap(),
        "# Hallo\n\n```heex\n<.example title=\"\n```\n\nLesen <.localized_link href=\"/Hello?a=>b\" data={%{label: \"Hello `>`\"}}>Hallo Welt</.localized_link> for Mehr.\n\n<.release_status\n status={@release_status} locale={@locale} />\n\nLesen <span title=\"Hello\">Hallo</span>.\n"
    );
    let count = provider.count();
    let replay = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(replay["skipped"], 1);
    assert_eq!(provider.count(), count);
}

#[test]
fn component_phrases_do_not_strand_articles_and_preserve_exact_tag_syntax() {
    let source = "The <.localized_link href=\"/guides/features/previews/xcode\">Xcode</.localized_link>, <.localized_link href=\"/guides/features/previews/gradle\">Gradle</.localized_link>, and <.localized_link href=\"/guides/features/previews/bazel\">Bazel</.localized_link> guides describe which outputs each workflow can publish.\n";
    let expected = source.replace("The ", "").replace("and ", "და ").replace(
        "guides describe which outputs each workflow can publish.",
        "სახელმძღვანელოები აღწერს, რომელი შედეგების გამოქვეყნება შეუძლია თითოეულ სამუშაო პროცესს.",
    );
    for mutation in ["", "tag-name", "attribute", "closing-tag", "extra-tag"] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'ka.md'}\ntargets: [ka]\nretries: 0\n---\n",
        );
        write(root.path(), "source.md", source);
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    // Georgian has no standalone equivalent of this English article.
                    // The released fragmenter sends it alone and fails validation.
                    if unit == "The" {
                        return String::new();
                    }
                    let translated = unit.replace("The ", "").replace("and ", "და ").replace(
                        "guides describe which outputs each workflow can publish.",
                        "სახელმძღვანელოები აღწერს, რომელი შედეგების გამოქვეყნება შეუძლია თითოეულ სამუშაო პროცესს.",
                    );
                    match mutation {
                        "tag-name" => translated.replace("localized_link", "renamed_link"),
                        "attribute" => translated.replace("href=", "other="),
                        "closing-tag" => translated.replace("</.localized_link>", ""),
                        "extra-tag" => format!("<.extra />{translated}"),
                        _ => translated,
                    }
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if mutation.is_empty() {
            success(result);
            assert_eq!(
                fs::read_to_string(root.path().join("ka.md")).unwrap(),
                expected
            );
            let before = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), before);
        } else {
            assert!(!result.status.success(), "accepted {mutation}");
            assert!(!root.path().join("ka.md").exists());
        }
    }
}

#[test]
fn captured_turkish_component_reordering_preserves_structure_and_recovery() {
    // Public source from tuist/tuist a4a65ba3767cab44a6d0d814f6fbcd2585d1ec41,
    // replayed with the completed Turkish response for unit 4, without inference.
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/component-reordering.json")).unwrap();
    let source = fixture["source"].as_str().unwrap().to_owned();
    let unit = fixture["unit"].as_str().unwrap().to_owned();
    let translation = fixture["translation"].as_str().unwrap().to_owned();
    let expected = source.replacen(&unit, &translation, 1);
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'tr.md'}\ntargets: [tr]\nfrontmatter: translate\nretries: 0\n---\n",
    );
    write(root.path(), "source.md", &source);
    let provider = Provider::new(move |units, _| {
        units
            .iter()
            .map(|text| {
                if text == &unit {
                    translation.clone()
                } else {
                    text.clone()
                }
            })
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("tr.md")).unwrap(),
        expected
    );
    let count = provider.count();
    assert_eq!(
        success(
            Command::new(env!("CARGO_BIN_EXE_l10n"))
                .args(["-C", root.path().to_str().unwrap(), "translate"])
                .env("L10N_API_URL", &provider.url)
                .env_remove("L10N_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .output()
                .unwrap(),
        )["skipped"],
        1
    );
    assert_eq!(provider.count(), count);
}

#[test]
fn component_reordering_keeps_complete_subtrees_inside_markdown_scopes() {
    let first = "<.link href=\"/first\">one `first` <.badge kind=\"one\" /></.link>";
    let second = "<.link href=\"/second\">two `second` <.badge kind=\"two\" /></.link>";
    for (template, allowed) in [
        ("LEFT and RIGHT", true),
        ("<.outer>LEFT and RIGHT</.outer>", true),
        ("<.outer>\n\nLEFT and RIGHT\n\n</.outer>", true),
        ("LEFT **RIGHT**", false),
        ("**LEFT** RIGHT", false),
        ("LEFT [RIGHT](/destination)", false),
        ("LEFT\nRIGHT", false),
        ("LEFT  \nRIGHT", false),
        ("LEFT\n\nRIGHT", false),
        ("LEFT\n\n```text\nunchanged\n```\n\nRIGHT", false),
        (
            "<.outer kind=\"one\">LEFT</.outer> <.outer kind=\"two\">RIGHT</.outer>",
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'tr.md'}\ntargets: [tr]\nretries: 0\n---\n",
        );
        let source = format!(
            "{}\n",
            template.replace("LEFT", first).replace("RIGHT", second)
        );
        write(root.path(), "source.md", &source);
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    unit.replace(first, "\0")
                        .replace(second, first)
                        .replace('\0', second)
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if allowed {
            success(result);
            assert_eq!(
                fs::read_to_string(root.path().join("tr.md")).unwrap(),
                format!(
                    "{}\n",
                    template.replace("LEFT", second).replace("RIGHT", first)
                )
            );
        } else {
            assert!(!result.status.success(), "accepted movement in {template}");
            assert!(!root.path().join("tr.md").exists());
        }
    }
}

#[test]
fn component_validation_rejects_mutations_and_malformed_trees() {
    let source = "Read <.outer><.link href=\"/경로?x=1\">one `first` <.badge kind=\"one\" /></.link> and <.link href=\"/second\">two `second` <.badge kind=\"two\" /></.link></.outer> with {name} at https://example.com/경로?x=1 now.\n";
    let tree = &source[..source.find(" with ").unwrap()];
    let swapped_code = tree
        .replace("`first`", "\0")
        .replace("`second`", "`first`")
        .replace('\0', "`second`");
    let swapped_children = tree
        .replace("kind=\"one\"", "\0")
        .replace("kind=\"two\"", "kind=\"one\"")
        .replace('\0', "kind=\"two\"");
    for (from, to) in [
        ("/경로?x=1", "/경로추가?x=1"),
        ("?x=1", "?x=2"),
        ("href=", "other="),
        (
            "https://example.com/경로?x=1",
            "https://example.com/경로?x=1추가",
        ),
        ("{name}", "{other}"),
        ("`first`", "`changed`"),
        ("`first`", ""),
        ("`first`", "`first` `first`"),
        ("one `first`", "one `second`"),
        ("<.badge kind=\"one\" />", "<.badge kind=\"two\" />"),
        ("</.link>", ""),
        ("</.outer>", "</.outer><.extra />"),
        ("</.outer>", "</.outer><.extra"),
        ("</.link></.outer>", "</.outer></.link>"),
        ("</.outer>", "</.outer></.extra>"),
        ("<.outer>", "<.outer><.outer>"),
    ]
    .into_iter()
    .chain([
        (tree, swapped_code.as_str()),
        (tree, swapped_children.as_str()),
    ]) {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'tr.md'}\ntargets: [tr]\nretries: 0\n---\n",
        );
        write(root.path(), "source.md", source);
        let changed = Arc::new(AtomicBool::new(false));
        let captured = changed.clone();
        let (original, replacement) = (from.to_owned(), to.to_owned());
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let result = unit.replace(&original, &replacement);
                    if result != *unit {
                        captured.store(true, Ordering::Relaxed);
                    }
                    result
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        assert!(
            changed.load(Ordering::Relaxed),
            "mutation never reached provider: {from:?}"
        );
        assert!(
            !result.status.success(),
            "accepted mutation {from:?} -> {to:?}"
        );
        assert!(!root.path().join("tr.md").exists());
    }
}

#[test]
fn atlas_correlation_is_allowlisted_and_does_not_change_retry_feedback() {
    let digest = "0123456789abcdef".repeat(4);
    for header in [digest.as_str(), "PRIVATE_HEADER_SENTINEL", &"a".repeat(65)] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nretries: 1\n---\n",
        );
        write(root.path(), "source.md", "Hello\n");
        let provider = Provider::with_response_headers(
            |units, index| {
                if index == 0 {
                    json!({"choices": [{"finish_reason": null, "message": {"content": null}}]})
                } else {
                    json!({"choices": [{"finish_reason": "stop", "message": {"content": serde_json::to_string(units).unwrap()}}]})
                }
            },
            vec![
                format!("x-atlas-inference-id: {header}").parse().unwrap(),
                "x-private: PRIVATE_HEADER_SENTINEL".parse().unwrap(),
            ],
        );
        let output = run(root.path(), Some(&provider), &["translate"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(provider.count(), 2);
        assert_eq!(
            fs::read_to_string(root.path().join("de.md")).unwrap(),
            "Hello\n"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("PRIVATE_HEADER_SENTINEL"), "{stderr}");
        assert_eq!(
            stderr.contains("Atlas completion response:"),
            header == digest
        );
        if header == digest {
            assert!(
                stderr.contains(&format!(
                    "correlation_id={digest}; status=200; output=\"de.md\""
                )),
                "{stderr}"
            );
        }
        let requests = provider.requests.lock().unwrap();
        let feedback = requests[1]["messages"][2]["content"].as_str().unwrap();
        assert!(!feedback.contains("correlation"));
        assert!(!feedback.contains(&digest));
        assert!(feedback.contains("provider did not finish translation (finish_reason: null; choices: 1; text_present: false; refusal_present: false; error_present: false)"));
    }
}

#[test]
fn reports_standard_finish_reasons_without_logging_untrusted_provider_values() {
    let standard = [
        (json!("length"), "length"),
        (json!("content_filter"), "content_filter"),
        (json!("tool_calls"), "tool_calls"),
        (json!("function_call"), "function_call"),
        (json!("PRIVATE_PROVIDER_VALUE"), "unrecognized"),
        (Value::Null, "null"),
        (json!(7), "invalid type"),
    ]
    .into_iter()
    .map(|(reason, expected)| (
        json!({"choices": [{"finish_reason": reason, "message": {"content": "[\"PRIVATE_PROVIDER_VALUE\"]"}}]}),
        format!("finish_reason: {expected}; choices: 1; text_present: true; refusal_present: false; error_present: false"),
    ));
    let malformed = [
        (json!({"error": {"message": "PRIVATE_PROVIDER_VALUE"}}), "finish_reason: missing; choices: missing or invalid; text_present: false; refusal_present: false; error_present: true"),
        (json!({"choices": []}), "finish_reason: missing; choices: 0; text_present: false; refusal_present: false; error_present: false"),
        (json!({"choices": [{"message": {"content": "PRIVATE_PROVIDER_VALUE", "refusal": "PRIVATE_PROVIDER_VALUE"}}]}), "finish_reason: missing; choices: 1; text_present: true; refusal_present: true; error_present: false"),
    ]
    .into_iter()
    .map(|(response, expected)| (response, expected.to_owned()));
    for (response, expected) in standard.chain(malformed) {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nretries: 0\n---\n",
        );
        write(root.path(), "source.md", "Hello\n");
        let provider = Provider::with_response(move |_, _| response.clone());
        let output = run(root.path(), Some(&provider), &["translate"]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(&expected), "{error}");
        assert!(!error.contains("PRIVATE_PROVIDER_VALUE"), "{error}");
        assert!(!root.path().join("de.md").exists());
    }
}

#[test]
fn markdown_retries_preserve_valid_neighboring_translations() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nretries: 1\n---\n",
    );
    write(
        root.path(),
        "source.md",
        "# Hello\n\nRead [Welcome](https://example.com) and **world**.\n",
    );
    let provider = Provider::new(|units, index| {
        german(units, index)
            .into_iter()
            .map(|text| match (index, text.as_str()) {
                (0, "Hallo") => "**Hallo**".into(),
                (_, "Lesen ") if index > 0 => "Siehe ".into(),
                _ => text,
            })
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("de.md")).unwrap(),
        "# Hallo\n\nLesen [Willkommen](https://example.com) and **Welt**.\n"
    );
}

#[test]
fn markdown_translates_phrases_across_inline_code_without_allowing_empty_or_changed_code() {
    let phrase = "The `TUIST_COVERAGE_PREFIX_MAPPING` environment variable (`1` or `0`) takes precedence over `prefixMapping`. This option applies on Xcode 27 and later.";
    let translated = "環境變數 `TUIST_COVERAGE_PREFIX_MAPPING`（`1` 或 `0`）優先於 `prefixMapping`。此選項適用於 Xcode 27 及更新版本。";
    for invalid in [
        String::new(),
        translated.replace("prefixMapping", "changedCode"),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'output.md'}\ntargets: [zh_Hant]\nretries: 1\n---\n",
        );
        write(root.path(), "source.md", &format!("{phrase}\n\nThe `FLAG`\n\n`MODE` behavior.\n\n`UNTOUCHED`\n\n```sh\necho never\n```\n"));
        let provider = Provider::new(move |units, index| {
            units
                .iter()
                .map(|unit| match unit.as_str() {
                    text if text == phrase => {
                        if index == 0 {
                            invalid.clone()
                        } else {
                            translated.into()
                        }
                    }
                    "The {L10N_CODE_0_0} environment variable ({L10N_CODE_0_1} or {L10N_CODE_0_2}) takes precedence over {L10N_CODE_0_3}. This option applies on Xcode 27 and later." =>
                        "環境變數 {L10N_CODE_0_0}（{L10N_CODE_0_1} 或 {L10N_CODE_0_2}）優先於 {L10N_CODE_0_3}。此選項適用於 Xcode 27 及更新版本。".into(),
                    "The `FLAG`" => "`FLAG` 旗標".into(),
                    "`MODE` behavior." => "`MODE` 行為。".into(),
                    // This reproduces the observed provider behavior on isolated articles.
                    "The" => String::new(),
                    other => other.to_owned(),
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(fs::read_to_string(root.path().join("output.md")).unwrap(), format!("{translated}\n\n`FLAG` 旗標\n\n`MODE` 行為。\n\n`UNTOUCHED`\n\n```sh\necho never\n```\n"));
        assert_eq!(provider.count(), 2);
        let before = provider.count();
        assert_eq!(
            success(run(root.path(), Some(&provider), &["translate"]))["skipped"],
            1
        );
        assert_eq!(provider.count(), before);
    }
}

#[test]
fn captured_spanish_inline_code_repairs_resume_without_changing_recovery_keys() {
    // Public rust.md and exact failed-run guidance at tuist/tuist 5d68d22.
    // The raw target is captured; the marker response simulates a compliant repair,
    // not a live-model reliability measurement.
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/spanish-inline-code.json")).unwrap();
    let source = fixture["source"].as_str().unwrap();
    let source_path = fixture["source_path"].as_str().unwrap();
    let output_path = fixture["output_path"].as_str().unwrap();
    let context = fixture["context"].as_str().unwrap();
    let unit = "`.cargo/config.toml`) and toolchain pins (`rust-toolchain`";
    let captured = ".cargo/config.toml`) y pins de toolchain (`rust-toolchain`";
    let translated = "`.cargo/config.toml`) y pins de toolchain (`rust-toolchain`";
    let shielded = "{L10N_CODE_25_0}) and toolchain pins ({L10N_CODE_25_1}";
    let repaired = "{L10N_CODE_25_0}) y pins de toolchain ({L10N_CODE_25_1}";
    let root = TempDir::new().unwrap();
    write(root.path(), "L10N.md", &format!(
        "---\nmodel: Translator\nsources: {{'{source_path}': '{output_path}'}}\ntargets: {{es: Spanish}}\nfrontmatter: translate\nretries: 2\n---\n{}",
        context.strip_suffix("\n\n").unwrap(),
    ));
    write(root.path(), source_path, source);
    assert_eq!(
        success(run(root.path(), None, &["plan"]))[0]["context"],
        context
    );
    let allow_repair = Arc::new(AtomicBool::new(false));
    let repair = allow_repair.clone();
    let provider = Provider::new(move |units, _| {
        units
            .iter()
            .map(|text| {
                if text == shielded && repair.load(Ordering::Relaxed) {
                    repaired.to_owned()
                } else if text == unit || text == shielded {
                    captured.to_owned()
                } else {
                    text.clone()
                }
            })
            .collect()
    });
    let rejected = run(root.path(), Some(&provider), &["translate"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("invalid translation unit 26"));
    assert!(!root.path().join(output_path).exists());
    let lock_path = format!(".10n/{source_path}/es.lock");
    assert!(!root.path().join(&lock_path).exists());
    let draft = fs::read_dir(root.path().join(".l10n/resume"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let staged: Vec<Option<String>> = serde_json::from_slice(&fs::read(draft).unwrap()).unwrap();
    assert_eq!(staged.len(), 68);
    assert_eq!(staged.iter().filter(|text| text.is_some()).count(), 67);
    assert!(staged[25].is_none());
    let before = provider.count();
    allow_repair.store(true, Ordering::Relaxed);
    let result = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(result["resumed_units"], 67);
    assert_eq!(provider.count() - before, 2);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(requests[before]["messages"][1]["content"].as_str().unwrap())
            .unwrap(),
        json!([unit])
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            requests[before + 1]["messages"][1]["content"]
                .as_str()
                .unwrap()
        )
        .unwrap(),
        json!([shielded])
    );
    assert_eq!(
        requests[0]["messages"][0],
        requests[before + 1]["messages"][0]
    );
    drop(requests);
    let expected = source.replacen(unit, translated, 1);
    assert_eq!(
        fs::read_to_string(root.path().join(output_path)).unwrap(),
        expected
    );
    let lock = fs::read(root.path().join(&lock_path)).unwrap();
    let replay = || {
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .args(["-C", root.path().to_str().unwrap(), "translate"])
            .env("L10N_API_URL", &provider.url)
            .env_remove("L10N_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .output()
            .unwrap()
    };
    assert_eq!(success(replay())["skipped"], 1);
    assert_eq!(fs::read(root.path().join(&lock_path)).unwrap(), lock);
    // Memory holds restored code, never request-only markers.
    fs::remove_file(root.path().join(output_path)).unwrap();
    fs::remove_file(root.path().join(&lock_path)).unwrap();
    assert_eq!(success(replay())["cached_units"], 68);
    assert_eq!(
        fs::read_to_string(root.path().join(output_path)).unwrap(),
        expected
    );
    write(root.path(), output_path, "Manual translation\n");
    assert_eq!(success(replay())["skipped"], 1);
    write(
        root.path(),
        source_path,
        &format!("{source}\nMore prose.\n"),
    );
    let rejected = replay();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("manual changes"));
    assert_eq!(
        fs::read_to_string(root.path().join(output_path)).unwrap(),
        "Manual translation\n"
    );
    assert_eq!(provider.count(), before + 2);
}

#[test]
fn markdown_code_repairs_preserve_exact_tokens_and_scopes() {
    let source = "Use `FIRST` and `SECOND` here.";
    let shielded = "Use {L10N_CODE_0_0} and {L10N_CODE_0_1} here.";
    let mut cases = vec![
        (
            source,
            shielded,
            "Aquí use {L10N_CODE_0_1} y {L10N_CODE_0_0}.".to_owned(),
            Some("Aquí use `SECOND` y `FIRST`."),
        ),
        (
            "Use `{L10N_CODE_0_0}` and ``a ` b`` beside {L10N_CODE_0_0}.",
            "Use {L10N_CODE_0__0} and {L10N_CODE_0__1} beside {L10N_CODE_0_0}.",
            "Use {L10N_CODE_0__0} and {L10N_CODE_0__1} beside {L10N_CODE_0_0}.".into(),
            Some("Use `{L10N_CODE_0_0}` and ``a ` b`` beside {L10N_CODE_0_0}."),
        ),
        (
            "Use `` first\nsecond `` here.",
            "Use {L10N_CODE_0_0} here.",
            "Use {L10N_CODE_0_0} here.".into(),
            Some("Use `` first\nsecond `` here."),
        ),
        (
            "Use `SAME` and `SAME` here.",
            shielded,
            "Use {L10N_CODE_0_0} and {L10N_CODE_0_0} here.".into(),
            None,
        ),
        (
            "Use <.link href=\"/first\">`FIRST` option</.link> and `SECOND` here.",
            "Use <.link href=\"/first\">{L10N_CODE_0_0} option</.link> and {L10N_CODE_0_1} here.",
            "Use <.link href=\"/first\">{L10N_CODE_0_0} option</.link> and {L10N_CODE_0_1} here."
                .into(),
            Some("Use <.link href=\"/first\">`FIRST` option</.link> and `SECOND` here."),
        ),
        // Restoring the same code multiset must not move it across a component.
        (
            "Use <.link href=\"/first\">`FIRST` option</.link> and `SECOND` here.",
            "Use <.link href=\"/first\">{L10N_CODE_0_0} option</.link> and {L10N_CODE_0_1} here.",
            "Use <.link href=\"/first\">{L10N_CODE_0_1} option</.link> and {L10N_CODE_0_0} here."
                .into(),
            None,
        ),
    ];
    for invalid in [
        shielded.replace("{L10N_CODE_0_0}", ""),
        shielded.replace("{L10N_CODE_0_0}", "{L10N_CODE_0_0}{L10N_CODE_0_0}"),
        shielded.replace("{L10N_CODE_0_0}", "{L10N_CODE_0_9}"),
        shielded.replace("{L10N_CODE_0_0}", "L10N_CODE_0_0}"),
        shielded.replace("{L10N_CODE_0_0}", "`CHANGED`"),
        shielded.replace("{L10N_CODE_0_0}", "`{L10N_CODE_0_0}`"),
        shielded.replace("{L10N_CODE_0_0}", "**{L10N_CODE_0_0}**"),
        format!("{shielded} `EXTRA`"),
    ] {
        cases.push((source, shielded, invalid, None));
    }
    let mixed = "Use `FIRST` with https://例え.テスト/道?name=値&mode=1 and {name} %1$s <.badge kind=\"stable\" />.";
    let mixed_shielded = "Use {L10N_CODE_0_0} with <https://例え.テスト/道?name=値&mode=1> and {name} %1$s <.badge kind=\"stable\" />";
    cases.push((mixed, mixed_shielded, mixed_shielded.into(), Some("Use `FIRST` with <https://例え.テスト/道?name=値&mode=1> and {name} %1$s <.badge kind=\"stable\" />.")));
    for (from, to) in [
        ("/道", "/違"),
        ("name=値", "name=違"),
        ("{name}", "{other}"),
        ("%1$s", "%1$d"),
        ("kind=\"stable\"", "kind=\"changed\""),
    ] {
        cases.push((
            mixed,
            mixed_shielded,
            mixed_shielded.replace(from, to),
            None,
        ));
    }
    for (source, expected_request, response, expected) in cases {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'es.md'}\ntargets: [es]\nretries: 1\n---\n",
        );
        write(root.path(), "source.md", &format!("{source}\n"));
        let returned = response.clone();
        let provider = Provider::new(move |units, index| {
            if index == 0 {
                units.iter().map(|text| text.replacen('`', "", 1)).collect()
            } else {
                vec![returned.clone()]
            }
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        assert_eq!(provider.count(), 2, "{source}");
        assert_eq!(
            serde_json::from_str::<Value>(
                provider.requests.lock().unwrap()[1]["messages"][1]["content"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            json!([expected_request]),
        );
        if let Some(expected) = expected {
            success(result);
            assert_eq!(
                fs::read_to_string(root.path().join("es.md")).unwrap(),
                format!("{expected}\n")
            );
        } else {
            assert!(!result.status.success(), "accepted {response}");
            assert!(!root.path().join("es.md").exists());
            assert!(!root.path().join(".10n/source.md/es.lock").exists());
        }
    }
}

#[test]
fn markdown_allows_inline_code_reordering_only_within_prose_boundaries() {
    let source = "To cache dependencies when using the default Xcode package integration, the best way is to specify a custom `clonedSourcePackagesDirPath` when resolving dependencies via `xcodebuild`. This can be done by adding the following to your `Tuist.swift` file:";
    let japanese = "Xcode の標準パッケージ統合で依存関係をキャッシュするには、`xcodebuild` で依存関係を解決する際にカスタムの `clonedSourcePackagesDirPath` を指定するのが最適です。`Tuist.swift` ファイルに以下を追加してください:";
    let korean = "기본 Xcode 패키지 통합에서 의존성을 캐시하려면 `xcodebuild`로 의존성을 해결할 때 사용자 지정 `clonedSourcePackagesDirPath`를 지정하는 것이 좋습니다. `Tuist.swift` 파일에 다음을 추가하면 됩니다:";
    for (original, translated, accepted) in [
        (source, japanese.to_owned(), true),
        (source, korean.to_owned(), true),
        (
            source,
            japanese.replace("clonedSourcePackagesDirPath", "CHANGED"),
            false,
        ),
        (
            source,
            japanese.replace("`xcodebuild`", "`xcodebuild` `xcodebuild`"),
            false,
        ),
        (source, japanese.replace("`xcodebuild`", ""), false),
        (
            source,
            japanese.replace("`xcodebuild`", "**`xcodebuild`**"),
            false,
        ),
        (source, japanese.replace("際に", "際に\n"), false),
        // Even with the same code multiset, moving code across emphasis is unsafe.
        (
            "Use `FIRST` and **`SECOND` option**.",
            "使用 `SECOND` と **`FIRST` オプション**。".into(),
            false,
        ),
        (
            "Use `FIRST` here.\n\nUse `SECOND` there.",
            "使用 `SECOND`。\n\n使用 `FIRST`。".into(),
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'output.md'}\ntargets: [ja]\nretries: 0\n---\n",
        );
        write(
            root.path(),
            "source.md",
            &format!("{original}\n\n```swift\nlet unchanged = true\n```\n"),
        );
        let original_units = original.to_owned();
        let translated_units = translated.clone();
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    if unit == &original_units {
                        translated_units.clone()
                    } else if unit.contains("`FIRST`") {
                        unit.replace("`FIRST`", "`SECOND`")
                    } else {
                        unit.replace("`SECOND`", "`FIRST`")
                    }
                })
                .collect()
        });
        let output = run(root.path(), Some(&provider), &["translate"]);
        if accepted {
            success(output);
            assert_eq!(
                fs::read_to_string(root.path().join("output.md")).unwrap(),
                format!("{translated}\n\n```swift\nlet unchanged = true\n```\n")
            );
            assert_eq!(
                success(
                    Command::new(env!("CARGO_BIN_EXE_l10n"))
                        .args(["-C", root.path().to_str().unwrap(), "translate"])
                        .env("L10N_API_URL", &provider.url)
                        .env_remove("L10N_API_KEY")
                        .env_remove("OPENAI_API_KEY")
                        .env_remove("GITHUB_OUTPUT")
                        .output()
                        .unwrap()
                )["skipped"],
                1
            );
            assert_eq!(provider.count(), 1);
        } else {
            assert!(!output.status.success(), "accepted {translated}");
            assert!(!root.path().join("output.md").exists());
        }
    }
}

#[test]
fn markdown_reuses_valid_fragment_memory_and_drafts_when_inline_syntax_joins_a_phrase() {
    for (phrase, translated) in [
        (
            "The `FLAG` setting controls `MODE` behavior.",
            "該 `FLAG` 設定控制 `MODE` 行為。",
        ),
        (
            "The <.link href=\"/flag\">setting controls</.link> behavior.",
            "該 <.link href=\"/flag\">設定控制</.link> 行為。",
        ),
    ] {
        let root = TempDir::new().unwrap();
        let config =
            "---\nsources: {'source.md': 'output.md'}\ntargets: [zh_Hant]\nretries: 0\n---\n";
        write(root.path(), "L10N.md", config);
        // Create accepted fragment memory through the CLI, not implementation-derived keys.
        write(
            root.path(),
            "source.md",
            "The\n\nsetting controls\n\nbehavior.\n\nKeep this.\n",
        );
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| match unit.as_str() {
                    "The" => "該".into(),
                    "setting controls" => "設定控制".into(),
                    "behavior." => "行為。".into(),
                    "Keep this." => "保留此項。".into(),
                    text if text == phrase => translated.into(),
                    other => other.to_owned(),
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let mut tree = Value::Null;
        for (draft, tampered) in [(false, false), (false, true), (true, false), (true, true)] {
            let fresh = TempDir::new().unwrap();
            write(fresh.path(), "L10N.md", config);
            write(
                fresh.path(),
                "source.md",
                &format!("{phrase}\n\nKeep this.\n"),
            );
            let mut fragments = std::collections::BTreeMap::new();
            for entry in fs::read_dir(root.path().join(".l10n/cache")).unwrap() {
                let entry = entry.unwrap();
                let bytes = fs::read_to_string(entry.path()).unwrap();
                fragments.insert(
                    bytes.clone(),
                    entry
                        .path()
                        .file_stem()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned(),
                );
                if !draft {
                    write(
                        fresh.path(),
                        &format!(".l10n/cache/{}", entry.file_name().to_str().unwrap()),
                        if tampered && bytes == "\"該\"" {
                            "\"\""
                        } else {
                            &bytes
                        },
                    );
                }
            }
            if draft {
                // Recreate the published 0.1.20 snapshot format from its original
                // fragment order and CLI-produced keys, not the new phrase keys.
                let values = ["該", "設定控制", "行為。", "保留此項。"];
                let keys = values
                    .iter()
                    .map(|value| fragments[&serde_json::to_string(value).unwrap()].clone())
                    .collect::<Vec<_>>();
                let key =
                    blake3::hash(&serde_json::to_vec(&json!(["l10n-resume", tree, keys])).unwrap())
                        .to_hex();
                let mut values = values.map(str::to_owned);
                if tampered {
                    values[0].clear();
                }
                write(
                    fresh.path(),
                    &format!(".l10n/resume/{key}.json"),
                    &serde_json::to_string(&values).unwrap(),
                );
            }
            let before = provider.count();
            let output = if tampered {
                run(fresh.path(), Some(&provider), &["translate"])
            } else {
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", fresh.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .output()
                    .unwrap()
            };
            let summary = success(output);
            assert_eq!(summary["translated_units"], usize::from(tampered));
            assert_eq!(provider.count() - before, usize::from(tampered));
            assert_eq!(
                fs::read_to_string(fresh.path().join("output.md")).unwrap(),
                format!("{translated}\n\n保留此項。\n")
            );
            let lock: Value = serde_json::from_slice(
                &fs::read(fresh.path().join(".10n/source.md/zh_Hant.lock")).unwrap(),
            )
            .unwrap();
            tree = lock["hash_tree"].clone();
            if draft {
                assert_eq!(summary["resumed_units"], if tampered { 1 } else { 2 });
                assert_eq!(
                    fs::read_dir(fresh.path().join(".l10n/resume"))
                        .unwrap()
                        .count(),
                    0
                );
            }
        }
    }
}

#[test]
fn markdown_keeps_entity_syntax_and_boundary_spaces_outside_translations() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'ja.md'}\ntargets: [ja]\nretries: 0\n---\n",
    );
    write(
        root.path(),
        "source.md",
        "Run the **&lt;Component&gt; Release Candidate** workflow.\n",
    );
    let provider = Provider::new(|units, _| {
        units
            .iter()
            .map(|unit| match unit.trim() {
                "Run the" => "実行".into(),
                "Component" => "コンポーネント".into(),
                "Release Candidate" => "リリース候補".into(),
                "workflow." => "ワークフロー。".into(),
                "&lt;" | "&gt;" => String::new(),
                other => other.to_owned(),
            })
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("ja.md")).unwrap(),
        "実行 **&lt;コンポーネント&gt; リリース候補** ワークフロー。\n"
    );
}

#[test]
fn markdown_delimits_bare_urls_without_accepting_url_mutations() {
    use pulldown_cmark::{Event, Parser, Tag};

    let source = "Add https://raw.githubusercontent.com/tuist/tuist/main/.amp/plugins/tuist-mac.ts to our workspace plugins.";
    let captured = "https://raw.githubusercontent.com/tuist/tuist/main/.amp/plugins/tuist-mac.ts를 워크스페이스 플러그인에 추가하세요.";
    for (source, captured, url) in [
        (
            source,
            captured,
            "https://raw.githubusercontent.com/tuist/tuist/main/.amp/plugins/tuist-mac.ts",
        ),
        (
            "Add https://例え.テスト/경로/파일.ts?이름=값 to plugins.",
            "https://例え.テスト/경로/파일.ts?이름=값을 추가하세요.",
            "https://例え.テスト/경로/파일.ts?이름=값",
        ),
        (
            "Add https://例え.テスト/경로/파일.ts to plugins.",
            "https://例え.テスト/경로/파일.ts를 추가하세요.",
            "https://例え.テスト/경로/파일.ts",
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'ko.md'}\ntargets: [ko]\nretries: 0\n---\n",
        );
        write(root.path(), "source.md", &format!("{source}\n"));
        // Replay the captured wording with the explicit URL boundary supplied
        // in the request. The ambiguous undelimited response remains invalid.
        let translated = captured.replace(url, &format!("<{url}>"));
        let reply = translated.clone();
        let provider = Provider::new(move |units, _| {
            assert_eq!(units, [source.replace(url, &format!("<{url}>"))]);
            vec![reply.clone()]
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(provider.count(), 1);
        let expected = format!("{translated}\n");
        assert_eq!(
            fs::read_to_string(root.path().join("ko.md")).unwrap(),
            expected
        );
        let links = Parser::new(&fs::read_to_string(root.path().join("ko.md")).unwrap())
            .filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. }) => Some(dest_url.into_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(links, [url]);
        let replay = || {
            success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .arg("-C")
                    .arg(root.path())
                    .arg("translate")
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .output()
                    .unwrap(),
            )
        };
        assert_eq!(replay()["changed"], json!([]));
        fs::remove_file(root.path().join("ko.md")).unwrap();
        assert_eq!(replay()["translated_units"], 0);
        assert_eq!(
            fs::read_to_string(root.path().join("ko.md")).unwrap(),
            expected
        );
        assert_eq!(provider.count(), 1);
        let lock = fs::read(root.path().join(".10n/source.md/ko.lock")).unwrap();

        let mut mutations = vec![
            "추가하세요.".into(),
            captured.into(),
            translated.replace(url, &format!("{url}변경")),
            translated.replace(&format!("<{url}>"), &format!("{url}변경")),
            translated.replace("https://", "http://"),
            translated.replacen(".ts", ".js", 1),
            translated.replacen(".ts", ".ts/다른경로", 1),
            translated.replacen(".ts", ".ts?extra=값", 1),
            translated.replacen(".ts", ".ts#다른위치", 1),
            translated.replacen(".ts", ".tsX", 1),
            translated.replacen(".ts", ".ts%2F", 1),
            format!("{translated} https://unexpected.example"),
            format!("{translated} {translated}"),
            format!("{translated} {{name}}"),
            format!("{translated} `code`"),
            format!("{translated} <.extra />"),
        ];
        if url.contains("例え") {
            mutations.extend([
                translated.replace("例え", "変更"),
                translated.replace("파일", "변경"),
            ]);
        }
        if url.contains('?') {
            mutations.push(translated.replace("이름=값", "이름=변경"));
        }
        for mutated in mutations {
            let invalid = Provider::new(move |_, _| vec![mutated.clone()]);
            assert!(!run(root.path(), Some(&invalid), &["translate"])
                .status
                .success());
            assert_eq!(invalid.count(), 1);
            assert_eq!(
                fs::read_to_string(root.path().join("ko.md")).unwrap(),
                expected
            );
            assert_eq!(
                fs::read(root.path().join(".10n/source.md/ko.lock")).unwrap(),
                lock
            );
        }
    }
}

#[test]
fn markdown_url_delimiters_preserve_literal_syntax_and_legacy_recovery() {
    for legacy in [false, true] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'ko.md'}\ntargets: [ko]\nretries: 0\n---\n",
        );
        let source = "Add https://example.com/tool.ts to plugins.\n\nKeep {name}.\n\nUse `https://code.example` and [docs](https://link.example) with <https://auto.example> and <.link href=\"https://component.example\">this</.link>.\n\n**https://bold.example**\n";
        write(root.path(), "source.md", source);
        let provider = Provider::new(|units, index| {
            units
                .iter()
                .map(|unit| {
                    if unit.starts_with("Add ") {
                        assert_eq!(unit, "Add <https://example.com/tool.ts> to plugins.");
                        "<https://example.com/tool.ts>를 추가하세요.".into()
                    } else if unit == "Keep {name}." && index == 0 {
                        String::new()
                    } else {
                        unit.to_owned()
                    }
                })
                .collect()
        });
        assert!(!run(root.path(), Some(&provider), &["translate"])
            .status
            .success());
        assert_eq!(provider.count(), 1);
        if legacy {
            let draft = fs::read_dir(root.path().join(".l10n/resume"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut values: Vec<Option<String>> =
                serde_json::from_slice(&fs::read(&draft).unwrap()).unwrap();
            values[0] = Some("https://example.com/tool.ts 를 추가하세요.".into());
            fs::write(draft, serde_json::to_vec(&values).unwrap()).unwrap();
        }
        let resumed = success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(resumed["translated_units"], 1);
        assert_eq!(provider.count(), 2);
        let expected = source
            .replace(
                "Add https://example.com/tool.ts to plugins.",
                if legacy {
                    "https://example.com/tool.ts 를 추가하세요."
                } else {
                    "<https://example.com/tool.ts>를 추가하세요."
                },
            )
            .replace("**https://bold.example**", "**<https://bold.example>**");
        assert_eq!(
            fs::read_to_string(root.path().join("ko.md")).unwrap(),
            expected
        );
        fs::remove_file(root.path().join("ko.md")).unwrap();
        let restored = success(
            Command::new(env!("CARGO_BIN_EXE_l10n"))
                .args(["-C", root.path().to_str().unwrap(), "translate"])
                .env("L10N_API_URL", &provider.url)
                .env_remove("L10N_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .env_remove("GITHUB_OUTPUT")
                .output()
                .unwrap(),
        );
        assert_eq!(restored["translated_units"], 0);
        assert_eq!(provider.count(), 2);
        assert_eq!(
            fs::read_to_string(root.path().join("ko.md")).unwrap(),
            expected
        );
    }
}

#[test]
fn prose_percentage_words_preserve_printf_tokens() {
    // Captured Spanish completion from the public coverage guide, replayed offline.
    let source = "It fails the run with exit status 3 when the total falls below the threshold, which is 90% unless you set one:";
    let translated = "Falla la ejecución con estado de salida 3 cuando el total cae por debajo del umbral, que es del 90% a menos que configures uno:";
    // Exact unit 17 of Tuist's runners guide at b4c6e207. Constructed responses
    // isolate the percentage phrase; failed hosted response bodies were not retained.
    let concurrency = "Air accounts have fixed concurrency limits: two standard macOS jobs (16 vCPU / 48 GB) and 16 vCPU / 64 GB on Linux. Pro and Enterprise accounts start at six standard macOS jobs (48 vCPU / 144 GB) and 64 vCPU / 128 GB on Linux, and Tuist automatically adds headroom based on recurring usage and recent queued work that cannot fit alongside active runners. While a limit is low (up to twelve standard macOS jobs, or 128 vCPU / 512 GB on Linux), it can grow as often as once an hour, with room for the most work your account ran or queued at once in the past hour plus 25% headroom. Above that, it grows at most once a day and by at most 50% at a time, up to a safety ceiling, so a sudden burst does not grant unlimited concurrency. Automatic adjustments only increase limits: existing grants and contractual minimum capacity are preserved. A higher account limit does not guarantee immediately available machines.";
    for (input, output, valid) in [
        (source.to_owned(), translated.to_owned(), true),
        (
            concurrency.into(),
            concurrency.replace("25% headroom", "25% de margen"),
            true,
        ),
        (
            concurrency.into(),
            concurrency.replace("25% headroom", "25%の余裕"),
            true,
        ),
        (
            "Budget: 25% headroom, 50% lower, 75% harder.".into(),
            "Presupuesto: 25% de margen, 50% menos, 75% más difícil.".into(),
            true,
        ),
        (
            "Budget: 25% headroom.".into(),
            "Presupuesto: 25% la capacidad.".into(),
            true,
        ),
        (
            "Formats: 25% hd 50% ld 75% lld %2$hd %.2lf % 4dunits.".into(),
            "Formatos: 25% hd 50% ld 75% lld %2$hd %.2lf % 4dunits.".into(),
            true,
        ),
        ("Format: 25% hd".into(), "Formato: 25% d".into(), false),
        ("Format: 50% ld".into(), "Formato: 50% d".into(), false),
        ("Format: 75% lld".into(), "Formato: 75% ld".into(), false),
        (
            "Budget: 25% headroom. Format: 25% hd".into(),
            "Presupuesto: 25% de margen.".into(),
            false,
        ),
        (
            "Budget: 25% headroom. Format: 25% 4dunits".into(),
            "Presupuesto: 25% de margen.".into(),
            false,
        ),
        (
            "Threshold: 90%.".into(),
            "Umbral: 90% a menos.".into(),
            true,
        ),
        (
            "Threshold: 90 % of the total.".into(),
            "Umbral: 90 % a menos.".into(),
            true,
        ),
        (
            format!("{source} Formats: % a % d %s %1$@ %.2f 50%d % 4dunits."),
            format!("{translated} Formats: % a % d %s %1$@ %.2f 50%d % 4dunits."),
            true,
        ),
        ("Format: 90% a".into(), "Formato: 90% d".into(), false),
        ("Format: 90% d".into(), "Formato: 90%d".into(), false),
        (
            format!("{source} Format: % a"),
            translated.to_owned(),
            false,
        ),
        (
            format!("{source} Format: % d"),
            format!("{translated} Formato: %a"),
            false,
        ),
        (
            "Threshold: 80% unless set.".into(),
            "Umbral: 90% a menos.".into(),
            false,
        ),
        (
            format!("{source} Format: 90% d"),
            translated.to_owned(),
            false,
        ),
        (
            format!("{source} Keep {{name}} `code` https://example.com/path?q=1"),
            format!("{translated} Keep {{other}} `code` https://example.com/path?q=1"),
            false,
        ),
        (
            format!("{source} Keep `code`"),
            format!("{translated} Keep `changed`"),
            false,
        ),
        (
            format!("{source} https://example.com/path?q=1"),
            format!("{translated} https://example.com/path?q=2"),
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'output.md'}\ntargets: [es]\nretries: 0\n---\n",
        );
        write(root.path(), "source.md", &format!("{input}\n"));
        let expected = output.clone();
        let provider = Provider::new(move |units, _| {
            assert_eq!(units.len(), 1);
            vec![output.clone()]
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if valid {
            success(result);
            assert_eq!(
                fs::read_to_string(root.path().join("output.md")).unwrap(),
                format!("{expected}\n")
            );
            // An unchanged rerun must reuse the validated translation without inference.
            let calls = provider.count();
            success(run(root.path(), Some(&provider), &["translate"]));
            assert_eq!(provider.count(), calls);
        } else {
            assert!(!result.status.success(), "accepted mutation: {input}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("protected tokens"));
            assert!(!root.path().join("output.md").exists());
        }
    }
}

#[test]
fn prose_percentages_translate_without_losing_real_printf_placeholders() {
    for (locale, budget, cap) in [
        ("ja", "ディスクの50%", "ディスクの80%"),
        ("es", "El 50% del disco.", "El 80 % del disco."),
    ] {
        let root = TempDir::new().unwrap();
        write(root.path(), "L10N.md", &format!("---\nsources: {{'source.md': 'output.md'}}\ntargets: [{locale}]\nretries: 0\n---\n"));
        write(root.path(), "source.md", "Budget: 50% of the disk.\n\nCap: 80 % of the disk.\n\nFormats: % d %s %1$@ %.2f 50%d % 4dunits.\n");
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| match unit.as_str() {
                    "Budget: 50% of the disk." => budget.into(),
                    "Cap: 80 % of the disk." => cap.into(),
                    other => other.to_owned(),
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let expected = format!("{budget}\n\n{cap}\n\nFormats: % d %s %1$@ %.2f 50%d % 4dunits.\n");
        assert_eq!(
            fs::read_to_string(root.path().join("output.md")).unwrap(),
            expected
        );
        let invalid =
            Provider::new(|units, _| units.iter().map(|unit| unit.replace("% d", "%d")).collect());
        let failed = run(root.path(), Some(&invalid), &["translate"]);
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("protected tokens"));
        assert_eq!(
            fs::read_to_string(root.path().join("output.md")).unwrap(),
            expected
        );
    }
}

#[test]
fn markdown_preserves_emphasis_boundary_punctuation_without_splitting_tokens() {
    for (source, expected, hello) in [
        ("**Hello**: Read.\n", "**안녕.**: 읽으세요.\n", "안녕."),
        ("*Hello*: Read.\n", "*안녕.*: 읽으세요.\n", "안녕."),
        ("~~Hello~~: Read.\n", "~~안녕.~~: 읽으세요.\n", "안녕."),
        ("Read:(**Hello**)\n", "읽기:(**“안녕”**)\n", "“안녕”"),
        ("Cafe\u{301}:(**Hello**)\n", "카페:(**“안녕”**)\n", "“안녕”"),
        ("**Hello**{name}\n", "**안녕**{name}\n", "안녕"),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'ko.md'}\ntargets: [ko]\nretries: 0\n---\n",
        );
        write(
            root.path(),
            "source.md",
            &format!("{source}\nHello world.\n"),
        );
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| match unit.as_str() {
                    "Hello" => hello.into(),
                    ": Read." | "Read." => "읽으세요.".into(),
                    "Read:(" | "Read" => "읽기".into(),
                    "Cafe\u{301}:(" | "Cafe\u{301}" => "카페".into(),
                    "Hello world." => "안녕하세요。".into(),
                    "{name}" => unit.clone(),
                    other => other.replace("name", "이름"),
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(
            fs::read_to_string(root.path().join("ko.md")).unwrap(),
            format!("{expected}\n안녕하세요。\n")
        );
    }
}

#[test]
fn incomplete_completions_retry_smaller_batches_without_accepting_partial_text() {
    for reason in [json!(null), json!("length")] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.json': 'de.json'}\ntargets: [de]\nretries: 2\n---\n",
        );
        let source = (0..85)
            .map(|i| format!("Hello {i} {{name}}"))
            .collect::<Vec<_>>();
        write(
            root.path(),
            "source.json",
            &serde_json::to_string(&source).unwrap(),
        );
        let provider = Provider::with_response(move |units, index| {
            if units.first().is_some_and(|unit| unit == "Hello 0 {name}") && units.len() > 10 {
                // Even a parseable array with intact protected tokens is not a
                // completed response. None of these candidates may be staged.
                return json!({"choices": [{"finish_reason": reason, "message": {"content": serde_json::to_string(&units.iter().map(|unit| format!("PRIVATE_PARTIAL {unit}")).collect::<Vec<_>>()).unwrap()}}]});
            }
            json!({"choices": [{"finish_reason": "stop", "message": {"content": serde_json::to_string(&german(units, index)).unwrap()}}]})
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        assert!(!String::from_utf8_lossy(&result.stderr).contains("PRIVATE_PARTIAL"));
        success(result);
        let expected = source
            .iter()
            .map(|unit| unit.replace("Hello", "Hallo"))
            .collect::<Vec<_>>();
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&fs::read(root.path().join("de.json")).unwrap())
                .unwrap(),
            expected
        );
        let requests = provider.requests.lock().unwrap();
        let batches = requests
            .iter()
            .map(|request| {
                serde_json::from_str::<Vec<String>>(
                    request["messages"][1]["content"].as_str().unwrap(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            batches.iter().map(Vec::len).collect::<Vec<_>>(),
            [40, 40, 5, 20, 20, 10, 10]
        );
        for (batch, range) in
            batches
                .iter()
                .zip([0..40, 40..80, 80..85, 0..20, 20..40, 0..10, 10..20])
        {
            assert_eq!(batch, &source[range]);
        }
        drop(requests);
        let calls = provider.count();
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(provider.count(), calls);
        // Request sizing is not part of unit identity or translation memory.
        fs::remove_file(root.path().join("de.json")).unwrap();
        fs::remove_file(root.path().join(".10n/source.json/de.lock")).unwrap();
        assert_eq!(
            success(run(root.path(), Some(&provider), &["translate"]))["cached_units"],
            85
        );
        assert_eq!(provider.count(), calls);
    }
}

#[test]
fn incomplete_retry_budget_is_bounded_and_failed_drafts_remain_reusable() {
    for (count, retries, reason, sizes) in [
        (45usize, 2, json!(null), vec![40, 5, 20, 20, 10, 10, 10, 10]),
        (45, 0, json!(null), vec![40, 5]),
        (1, 2, json!(null), vec![1, 1, 1]),
        (45, 2, json!("content_filter"), vec![40, 5, 40, 40]),
        // A completed but malformed array is not an incomplete completion.
        (45, 2, json!("stop"), vec![40, 5, 40, 40]),
    ] {
        let root = TempDir::new().unwrap();
        write(root.path(), "L10N.md", &format!("---\nsources: {{'source.json': 'de.json'}}\ntargets: [de]\nretries: {retries}\n---\n"));
        let source = (0..count)
            .map(|i| format!("Hello {i} {{name}}"))
            .collect::<Vec<_>>();
        write(
            root.path(),
            "source.json",
            &serde_json::to_string(&source).unwrap(),
        );
        write(root.path(), "de.json", "previous output\n");
        let failing = Arc::new(AtomicBool::new(true));
        let fail = failing.clone();
        let provider = Provider::with_response(move |units, index| {
            if fail.load(Ordering::Relaxed) && units[0] != "Hello 40 {name}" {
                return json!({"choices": [{"finish_reason": reason, "message": {"content": "[]"}}]});
            }
            json!({"choices": [{"finish_reason": "stop", "message": {"content": serde_json::to_string(&german(units, index)).unwrap()}}]})
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        assert!(!result.status.success());
        assert_eq!(
            fs::read_to_string(root.path().join("de.json")).unwrap(),
            "previous output\n"
        );
        assert!(!root.path().join(".10n/source.json/de.lock").exists());
        assert!(!root.path().join(".l10n/cache").exists());
        assert_eq!(
            provider
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| serde_json::from_str::<Vec<String>>(
                    request["messages"][1]["content"].as_str().unwrap()
                )
                .unwrap()
                .len())
                .collect::<Vec<_>>(),
            sizes
        );
        if count > 40 {
            let draft = fs::read_dir(root.path().join(".l10n/resume"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let staged: Vec<Option<String>> =
                serde_json::from_slice(&fs::read(draft).unwrap()).unwrap();
            assert!(staged[..40].iter().all(Option::is_none));
            assert_eq!(
                staged[40..],
                source[40..]
                    .iter()
                    .map(|unit| Some(unit.replace("Hello", "Hallo")))
                    .collect::<Vec<_>>()
            );
        }
        failing.store(false, Ordering::Relaxed);
        let before = provider.count();
        let summary = success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(summary["resumed_units"], count.saturating_sub(40));
        assert_eq!(provider.count(), before + 1);
        assert_eq!(
            serde_json::from_slice::<Vec<String>>(&fs::read(root.path().join("de.json")).unwrap())
                .unwrap(),
            source
                .iter()
                .map(|unit| unit.replace("Hello", "Hallo"))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn retries_give_every_batch_its_initial_attempt_before_repairing_failures() {
    for incomplete in [false, true] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nretries: 1\n---\n",
        );
        let source = (0..125)
            .map(|i| format!("Hello {i}"))
            .collect::<Vec<_>>()
            .join("\n\n")
            + "\n";
        write(root.path(), "source.md", &source);
        let seen = Mutex::new(std::collections::BTreeSet::new());
        let provider = Provider::with_response(move |units, index| {
            let mut translated = german(units, index);
            for (source, output) in units.iter().zip(&mut translated) {
                if ["Hello 0", "Hello 40", "Hello 80", "Hello 120"].contains(&source.as_str())
                    && seen.lock().unwrap().insert(source.clone())
                {
                    output.clear();
                }
            }
            if incomplete && translated.iter().any(String::is_empty) {
                json!({"choices": [{"finish_reason": null, "message": {"content": null}}]})
            } else {
                json!({"choices": [{"finish_reason": "stop", "message": {"content": serde_json::to_string(&translated).unwrap()}}]})
            }
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(
            fs::read_to_string(root.path().join("de.md")).unwrap(),
            source.replace("Hello", "Hallo")
        );
    }
}

#[test]
fn retains_json_frontmatter_for_tuist_documentation() {
    let root = TempDir::new().unwrap();
    write(root.path(), "L10N.md", "---\nsources: {'source.md': 'de.md'}\ntargets: [de]\nfrontmatter: translate\nretries: 0\n---\n");
    write(
        root.path(),
        "source.md",
        "---\n{\"title\":\"Hello\",\"order\":7}\n---\n# Welcome\n",
    );
    let yaml = Provider::new(|units, _| {
        units
            .iter()
            .map(|s| {
                if s.starts_with('{') {
                    "title: Hallo\norder: 7\n".into()
                } else {
                    "Willkommen".into()
                }
            })
            .collect()
    });
    let rejected = run(root.path(), Some(&yaml), &["translate"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("JSON frontmatter"));
    assert!(!root.path().join("de.md").exists());
    // Valid JSON need not end with a newline. Delimiters belong to the renderer.
    let provider = Provider::new(|units, index| {
        german(units, index)
            .into_iter()
            .map(|text| text.trim_end_matches(['\r', '\n']).to_owned())
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("de.md")).unwrap(),
        "---\n{\"title\":\"Hallo\",\"order\":7}\n---\n# Willkommen\n"
    );
    write(
        root.path(),
        "source.md",
        "---\r\n{\"title\":\"Hello\",\"order\":7}\r\n---\r\n# Welcome\r\n",
    );
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(root.path().join("de.md")).unwrap(),
        "---\r\n{\"title\":\"Hallo\",\"order\":7}\r\n---\r\n# Willkommen\r\n"
    );
}

#[test]
fn imports_glossia_locks_and_records_git_provenance_without_blessing_external_edits() {
    let root = TempDir::new().unwrap();
    let mut legacy: Value =
        serde_json::from_str(include_str!("fixtures/glossia.lock.json")).unwrap();
    let source = legacy["source_path"].as_str().unwrap().to_owned();
    let output = legacy["output_path"].as_str().unwrap().to_owned();
    let path = format!(".10n/{source}/de.lock");
    write(
        root.path(),
        "L10N.md",
        &format!("---\nsources: {{'{source}': '{output}'}}\ntargets: [de]\n---\n"),
    );
    write(root.path(), &source, "Hello");
    write(root.path(), &output, "Hallo");
    write(root.path(), &path, &legacy.to_string());
    let provider = Provider::new(german);
    let rejected = run(root.path(), Some(&provider), &["translate"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("manual changes"));
    assert_eq!(provider.count(), 0);
    // An independently calculated SHA-256 for the fixture target, not the CLI's helper.
    legacy["output_hash"] =
        json!("753692ec36adb4c794c973945eb2a99c1649703ea6f76bf259abb4fb838e013e");
    write(root.path(), &path, &legacy.to_string());
    assert!(Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(root.path())
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture"
        ])
        .current_dir(root.path())
        .status()
        .unwrap()
        .success());
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root.path())
        .output()
        .unwrap();
    let translated = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(translated["changed"], json!([path]));
    let lock: Value = serde_json::from_slice(&fs::read(root.path().join(&path)).unwrap()).unwrap();
    assert_eq!(lock["output_hash"], legacy["output_hash"]);
    assert_ne!(lock["hash"], legacy["hash"]);
    assert_eq!(lock["hash"], lock["hash_tree"]["root"]["hash"]);
    assert_eq!(lock["baseline_schema_version"], 1);
    assert_eq!(lock["protection_state"], "recorded");
    assert_eq!(
        lock["source_commit_sha"],
        String::from_utf8_lossy(&head.stdout).trim()
    );
    assert!(lock["translation_session_id"].is_null());
    assert_eq!(
        success(run(root.path(), Some(&provider), &["translate"]))["skipped"],
        1
    );
    assert_eq!(provider.count(), 1);
    write(root.path(), &path, "{broken");
    let invalid = run(root.path(), Some(&provider), &["translate"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid translation lock"));
    assert_eq!(provider.count(), 1);
}

#[test]
fn gettext_locks_ignore_reference_churn_reuse_messages_and_invalidate_on_context_changes() {
    let root = TempDir::new().unwrap();
    let configure = |context| {
        write(root.path(), "L10N.md", &format!("---\nsources: {{'source.pot': 'de.po'}}\ntargets: [de]\nretries: 0\n---\n{context}\n"))
    };
    configure("Initial voice");
    let source = "msgid \"\"\nmsgstr \"\"\n\"Content-Type: text/plain; charset=UTF-8\\n\"\n\n#: src/b.rs:2 src/a.rs:9\nmsgid \"Hello\"\nmsgstr \"\"\n\nmsgid \"One file\"\nmsgid_plural \"Many files\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n";
    write(root.path(), "source.pot", source);
    let provider = Provider::new(|units, index| {
        units
            .iter()
            .map(|text| {
                let mut catalog = rspolib::pofile(text.as_str()).unwrap();
                catalog.metadata.insert("Language".into(), "de".into());
                catalog
                    .metadata
                    .insert("Plural-Forms".into(), "nplurals=2; plural=(n != 1);".into());
                for entry in &mut catalog.entries {
                    if entry.msgid_plural.is_some() {
                        entry.msgstr_plural = vec!["Eine Datei".into(), "Viele Dateien".into()];
                    } else {
                        entry.msgstr = Some(
                            match entry.msgid.as_str() {
                                "Hello" if index == 0 => "Hallo",
                                "Hello" => "Servus",
                                "More" => "Mehr",
                                _ => panic!("unexpected fixture msgid"),
                            }
                            .into(),
                        );
                    }
                }
                catalog.to_string()
            })
            .collect()
    });
    success(run(root.path(), Some(&provider), &["translate"]));
    let baseline = fs::read(root.path().join(".10n/source.pot/de.lock")).unwrap();
    let churn = source.replace(
        "#: src/b.rs:2 src/a.rs:9",
        "#: src/a.rs:99\n#: src/b.rs:44 src/a.rs:42",
    );
    write(root.path(), "source.pot", &churn);
    let noop = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(noop["changed"], json!([]));
    assert_eq!(provider.count(), 1);
    assert_eq!(
        fs::read(root.path().join(".10n/source.pot/de.lock")).unwrap(),
        baseline
    );
    write(
        root.path(),
        "source.pot",
        &format!("{churn}\nmsgid \"More\"\nmsgstr \"\"\n"),
    );
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(provider.count(), 2);
    let request = provider.requests.lock().unwrap()[1]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!request.contains("Hello"));
    assert!(!request.contains("One file"));
    let catalog = rspolib::pofile(
        fs::read_to_string(root.path().join("de.po"))
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert_eq!(catalog.entries[0].msgstr.as_deref(), Some("Hallo"));
    assert_eq!(
        catalog.entries[0].occurrences[0],
        ("src/a.rs".into(), "99".into())
    );
    assert_eq!(
        catalog.entries[1].msgstr_plural,
        ["Eine Datei", "Viele Dateien"]
    );
    assert_eq!(catalog.entries[2].msgstr.as_deref(), Some("Mehr"));
    configure("Changed voice");
    success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(provider.count(), 3);
    let request = provider.requests.lock().unwrap()[2]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(request.contains("Hello") && request.contains("One file") && request.contains("More"));
    let catalog = rspolib::pofile(
        fs::read_to_string(root.path().join("de.po"))
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert_eq!(catalog.entries[0].msgstr.as_deref(), Some("Servus"));
}

#[test]
fn gettext_large_catalogs_bound_cold_and_incremental_units_and_roll_back_invalid_entries() {
    fn serialize(catalog: &rspolib::POFile) -> String {
        let mut header = catalog.clone();
        header.entries.clear();
        let mut output = header.to_string();
        for entry in &catalog.entries {
            output.push('\n');
            output.push_str(&entry.to_string_with_wrapwidth(usize::MAX));
        }
        output
    }
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'source.pot': 'de.po'}\ntargets: [de]\nretries: 0\n---\n",
    );
    let mut source = String::from("# Dashboard builds\nmsgid \"\"\nmsgstr \"\"\n\"Content-Type: text/plain; charset=UTF-8\\n\"\n\n");
    // Comparable to the 123 KB / 614-msgid dashboard template, without an external fixture.
    for index in 0..613 {
        source.push_str(&format!("#. Dashboard build status and duration display for the selected project and platform\n#: lib/tuist_web/live/dashboard_builds.ex:{index}\n#, elixir-format\nmsgctxt \"panel {}\"\nmsgid \"Build {index} for %{{name}}\"\n", index % 3));
        if index % 7 == 0 {
            source.push_str(&format!("msgid_plural \"Builds {index} for %{{names}}\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n\n"));
        } else {
            source.push_str("msgstr \"\"\n\n");
        }
    }
    assert!(source.len() > 123_000);
    write(root.path(), "source.pot", &source);
    let translate = |units: &[String], _: usize| {
        units
            .iter()
            .map(|unit| {
                // A whole-catalog-sized unit is rejected, not silently handled by the fake.
                if unit.len() > 6_000 {
                    return String::new();
                }
                let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                catalog.metadata.insert("Language".into(), "de".into());
                catalog
                    .metadata
                    .insert("Plural-Forms".into(), "nplurals=2; plural=(n != 1);".into());
                for entry in &mut catalog.entries {
                    entry.flags.retain(|flag| flag != "fuzzy");
                    if let Some(plural) = &entry.msgid_plural {
                        entry.msgstr_plural = vec![
                            entry.msgid.replace("Build", "Bau"),
                            plural.replace("Builds", "Bauten"),
                        ];
                    } else {
                        entry.msgstr = Some(entry.msgid.replace("Build", "Bau"));
                    }
                }
                serialize(&catalog)
            })
            .collect::<Vec<_>>()
    };
    let provider = Provider::new(translate);
    let first = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(first["translated_units"], 613);
    assert!(provider.count() > 1);
    for request in provider.requests.lock().unwrap().iter() {
        let units: Vec<String> =
            serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert!(units.len() <= 40);
        for unit in units {
            assert!(unit.len() < 6_000);
            assert_eq!(rspolib::pofile(unit.as_str()).unwrap().entries.len(), 1);
        }
    }
    let baseline = fs::read_to_string(root.path().join("de.po")).unwrap();
    let original = rspolib::pofile(source.as_str()).unwrap();
    let output = rspolib::pofile(baseline.as_str()).unwrap();
    assert_eq!(output.header, original.header);
    assert_eq!(output.metadata["Language"], "de");
    assert_eq!(output.entries.len(), original.entries.len());
    for (source, target) in original.entries.iter().zip(&output.entries) {
        assert_eq!(source.msgid, target.msgid);
        assert_eq!(source.msgid_plural, target.msgid_plural);
        assert_eq!(source.msgctxt, target.msgctxt);
        assert_eq!(source.comment, target.comment);
        assert_eq!(source.occurrences, target.occurrences);
        if let Some(plural) = &source.msgid_plural {
            assert_eq!(
                target.msgstr_plural[0],
                source.msgid.replace("Build", "Bau")
            );
            assert_eq!(target.msgstr_plural[1], plural.replace("Builds", "Bauten"));
        }
    }
    let count = provider.count();
    assert_eq!(
        success(run(root.path(), Some(&provider), &["translate"]))["skipped"],
        1
    );
    assert_eq!(provider.count(), count);
    let lock = fs::read(root.path().join(".10n/source.pot/de.lock")).unwrap();
    let cache_files = fs::read_dir(root.path().join(".l10n/cache"))
        .unwrap()
        .count();
    // More than one engine batch must also be bounded when only missing entries are sent.
    let changed = source
        .replace("Build ", "New build ")
        .replace("Builds ", "New builds ")
        .replace("New build 1 for", "Build 1 for");
    write(root.path(), "source.pot", &changed);
    for corruption in [
        "context",
        "msgid",
        "msgid_plural",
        "plural-token",
        "plural-count",
        "entry-count",
        "fuzzy",
    ] {
        let invalid = Provider::new(move |units, index| {
            let mut translated = translate(units, index);
            for unit in &mut translated {
                let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                let entry = &mut catalog.entries[0];
                match corruption {
                    "context" => entry.msgctxt = Some("diagnostic-private-value".into()),
                    "msgid" => entry.msgid = "diagnostic-private-value".into(),
                    "msgid_plural" if entry.msgid_plural.is_some() => {
                        entry.msgid_plural = Some("diagnostic-private-value".into())
                    }
                    "plural-token" if entry.msgid_plural.is_some() => {
                        entry.msgstr_plural[1] = "Lost placeholder".into()
                    }
                    "plural-count" if entry.msgid_plural.is_some() => {
                        entry.msgstr_plural.pop();
                    }
                    "entry-count" => catalog.entries.clear(),
                    "fuzzy" => entry.flags.push("fuzzy".into()),
                    _ => {}
                }
                *unit = serialize(&catalog);
            }
            translated
        });
        let rejected = run(root.path(), Some(&invalid), &["translate"]);
        assert!(!rejected.status.success(), "accepted {corruption}");
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        let field = match corruption {
            "context" => Some("msgctxt"),
            "msgid" | "msgid_plural" => Some(corruption),
            _ => None,
        };
        if let Some(field) = field {
            assert!(
                stderr.contains(&format!("gettext entry 1 field {field} changed")),
                "{stderr}"
            );
        } else if corruption == "entry-count" {
            assert!(
                stderr.contains("gettext active entry count changed"),
                "{stderr}"
            );
        }
        assert!(!stderr.contains("diagnostic-private-value"), "{stderr}");
        assert_eq!(
            fs::read_to_string(root.path().join("de.po")).unwrap(),
            baseline
        );
        assert_eq!(
            fs::read(root.path().join(".10n/source.pot/de.lock")).unwrap(),
            lock
        );
        assert_eq!(
            fs::read_dir(root.path().join(".l10n/cache"))
                .unwrap()
                .count(),
            cache_files
        );
    }
    let incremental = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(incremental["translated_units"], 612);
    assert!(provider.count() > count + 1);
    let output = fs::read_to_string(root.path().join("de.po")).unwrap();
    assert_eq!(
        rspolib::pofile(output.as_str()).unwrap().entries[1].msgstr,
        rspolib::pofile(baseline.as_str()).unwrap().entries[1].msgstr
    );
    for request in &provider.requests.lock().unwrap()[count..] {
        assert!(!request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Build 1 for"));
    }
    let count = provider.count();
    assert_eq!(
        success(run(root.path(), Some(&provider), &["translate"]))["skipped"],
        1
    );
    assert_eq!(provider.count(), count);
}

#[test]
fn gettext_empty_and_header_only_catalogs_translate_and_reuse_target_metadata() {
    for source in [
        "",
        "# Header only\nmsgid \"\"\nmsgstr \"\"\n\"Content-Type: text/plain; charset=UTF-8\\n\"\n",
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'source.po': 'de.po'}\ntargets: [de]\nretries: 0\n---\n",
        );
        write(root.path(), "source.po", source);
        let provider = Provider::new(|units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog.metadata.insert("Language".into(), "de".into());
                    catalog
                        .metadata
                        .insert("Plural-Forms".into(), "nplurals=2; plural=(n != 1);".into());
                    catalog.to_string()
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let output = fs::read_to_string(root.path().join("de.po")).unwrap();
        assert_eq!(
            rspolib::pofile(output.as_str()).unwrap().metadata["Language"],
            "de"
        );
        assert_eq!(
            success(run(root.path(), Some(&provider), &["translate"]))["skipped"],
            1
        );
        assert_eq!(provider.count(), 1);
    }
}

#[test]
fn structured_gettext_translates_values_and_keeps_catalog_structure() {
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'checks.pot': 'out.po'}\ntargets: [pt]\nretries: 1\n---\n",
    );
    write(
        root.path(),
        "checks.pot",
        r#"msgid ""
msgstr ""

#: checks.ex:548
#, fuzzy
msgctxt "CI"
msgid "Job:"
msgstr ""

msgid "One check"
msgid_plural "%{count} checks"
msgstr[0] ""
msgstr[1] ""
"#,
    );
    let provider = Provider::new(|_, attempt| {
        if attempt == 0 {
            vec![
                "msgid \"\"\nmsgstr \"Language: pt\\n\"\n".into(),
                "Uma verificação".into(),
                "%{count} verificações".into(),
            ]
        } else {
            vec!["Tarefa:".into()]
        }
    });
    success(
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .arg("-C")
            .arg(root.path())
            .arg("translate")
            .env("L10N_API_URL", &provider.url)
            .env("L10N_API_KEY", "test")
            .env("L10N_STRUCTURED_OUTPUT", "true")
            .output()
            .unwrap(),
    );
    let requests = provider.requests.lock().unwrap();
    let inputs: Value =
        serde_json::from_str(requests[0]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(inputs[0]["text"], "Job:");
    assert_eq!(inputs[0]["context"], "CI");
    assert_eq!(inputs[1]["counts"], json!([1]));
    assert_eq!(inputs[2]["text"], "%{count} checks");
    assert_eq!(
        requests[0]["response_format"]["json_schema"]["schema"]["minItems"],
        3
    );
    assert_eq!(
        requests[1]["response_format"]["json_schema"]["schema"]["maxItems"],
        1
    );
    let out = fs::read_to_string(root.path().join("out.po")).unwrap();
    assert!(out.contains("#: checks.ex:548"));
    let catalog = rspolib::pofile(out.as_str()).unwrap();
    assert_eq!(catalog.metadata["Language"], "pt");
    assert_eq!(
        catalog.metadata["Plural-Forms"],
        "nplurals=2; plural=(n != 1);"
    );
    assert_eq!(catalog.entries[0].msgctxt.as_deref(), Some("CI"));
    assert_eq!(catalog.entries[0].msgid, "Job:");
    assert!(!catalog.entries[0].fuzzy());
    assert_eq!(catalog.entries[0].msgstr.as_deref(), Some("Tarefa:"));
    assert_eq!(
        catalog.entries[1].msgstr_plural,
        ["Uma verificação", "%{count} verificações"]
    );
}

#[test]
fn gettext_units_agree_on_the_language_when_the_target_has_none() {
    // Each message is translated alone, so models write the header differently
    // from one unit to the next. Without a target Language, the locale decides.
    let pot = "msgid \"\"\nmsgstr \"\"\n\nmsgid \"Hello\"\nmsgstr \"\"\n\nmsgid \"World\"\nmsgstr \"\"\n\nmsgid \"Again\"\nmsgstr \"\"\n";
    for (locale, existing, expected) in [
        ("es", None, "es"),
        ("zh-Hant", None, "zh_Hant"),
        (
            "es",
            Some("msgid \"\"\nmsgstr \"MIME-Version: 1.0\\n\"\n"),
            "es",
        ),
        (
            "es",
            Some("msgid \"\"\nmsgstr \"Language: es_ES\\n\"\n"),
            "es_ES",
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'dashboard.pot': 'out.po'}}\ntargets: [{locale}]\nretries: 0\n---\n"),
        );
        write(root.path(), "dashboard.pot", pot);
        if let Some(existing) = existing {
            write(root.path(), "out.po", existing);
        }
        let provider = Provider::new(|units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog.metadata.clear();
                    let entry = &mut catalog.entries[0];
                    let (language, text) = match entry.msgid.as_str() {
                        "Hello" => (Some("Spanish"), "Hola"),
                        "World" => (None, "Mundo"),
                        _ => (Some("es"), "Otra vez"),
                    };
                    entry.msgstr = Some(text.into());
                    if let Some(language) = language {
                        catalog.metadata.insert("Language".into(), language.into());
                    }
                    catalog.to_string()
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let output = fs::read_to_string(root.path().join("out.po")).unwrap();
        let catalog = rspolib::pofile(output.as_str()).unwrap();
        assert_eq!(catalog.metadata["Language"], expected);
        assert_eq!(
            catalog
                .entries
                .iter()
                .map(|entry| entry.msgstr.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["Hola", "Mundo", "Otra vez"]
        );
    }
}

#[test]
fn gettext_units_use_target_plural_forms_and_interpolated_percentages() {
    // Exact Tuist dashboard.pot entries whose units never converged: its header
    // has no Plural-Forms, and %{peak}% read as a printf conversion.
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/ops_account_live.ex:1269
#, elixir-autogen, elixir-format
msgid "Kura disk claim lowered to %{claim}. %{count} running instance keeps its cache and evicts down to the new budget."
msgid_plural "Kura disk claim lowered to %{claim}. %{count} running instances keep their caches and evict down to the new budget."
msgstr[0] ""
msgstr[1] ""

#: lib/tuist_web/live/ops_account_live.ex:1284
#, elixir-autogen, elixir-format
msgid "Kura disk claim raised to %{claim}. Up to %{count} running instance rebuilds its volumes, one replica at a time behind the standby that keeps serving."
msgid_plural "Kura disk claim raised to %{claim}. Up to %{count} running instances rebuild their volumes, one replica at a time behind the standby that keeps serving."
msgstr[0] ""
msgstr[1] ""

#: lib/tuist_web/live/ops_account_live.ex:1047
#, elixir-autogen, elixir-format
msgid "The cache in %{region} has not filled past %{peak}% of the disk it reserves, and has discarded nothing."
msgstr ""
"#;
    let header = |locale: &str, forms: &str| {
        format!("msgid \"\"\nmsgstr \"Language: {locale}\\nPlural-Forms: {forms}\\n\"\n")
    };
    let arabic = "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);";
    // (locale, existing Plural-Forms, returned plural forms, mutation, accepted)
    for (locale, forms, count, mutate, valid) in [
        ("es", "nplurals=2; plural=(n != 1);", 2, "", true),
        ("ar", arabic, 6, "", true),
        ("ar", arabic, 2, "", false),
        ("es", "nplurals=2; plural=(n != 1);", 2, "%{claim}", false),
        ("es", "nplurals=2; plural=(n != 1);", 2, "%{peak}", false),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'dashboard.pot': '{locale}.po'}}\ntargets: [{locale}]\nretries: 0\n---\n"),
        );
        write(root.path(), "dashboard.pot", pot);
        let existing = header(locale, forms);
        write(root.path(), &format!("{locale}.po"), &existing);
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    // Models return headers without the target plural rules, or
                    // with another language. The target catalog's header wins.
                    catalog.metadata.clear();
                    catalog.metadata.insert("Language".into(), "fr".into());
                    for entry in &mut catalog.entries {
                        let translate = |s: &str| {
                            s.replace("Kura disk claim", "Reclamo de disco de Kura")
                                .replace("%{peak}% of the disk", "%{peak} % del disco")
                                .replace(mutate, "")
                        };
                        if let Some(plural) = entry.msgid_plural.clone() {
                            entry.msgstr_plural = (0..count)
                                .map(|i| translate(if i == 0 { &entry.msgid } else { &plural }))
                                .collect();
                        } else if !entry.msgid.is_empty() {
                            entry.msgstr = Some(translate(&entry.msgid));
                        }
                    }
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let output = fs::read_to_string(root.path().join(format!("{locale}.po"))).unwrap();
        if valid {
            success(result);
            let catalog = rspolib::pofile(output.as_str()).unwrap();
            assert_eq!(catalog.metadata["Plural-Forms"], forms);
            assert_eq!(catalog.metadata["Language"], locale);
            assert_eq!(catalog.entries[0].msgstr_plural.len(), count);
            assert!(catalog.entries[2]
                .msgstr
                .as_deref()
                .unwrap()
                .contains("%{peak} % del disco"));
            // An unchanged rerun reuses the validated catalog without inference.
            let calls = provider.count();
            success(run(root.path(), Some(&provider), &["translate"]));
            assert_eq!(provider.count(), calls);
        } else {
            assert!(
                !result.status.success(),
                "accepted {locale} {count} {mutate}"
            );
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                stderr.contains("protected tokens") || stderr.contains("plural count mismatch"),
                "{stderr}"
            );
            assert_eq!(output, existing);
        }
    }
}

#[test]
fn gettext_single_value_plural_forms_may_omit_count_and_percent_escapes_stay() {
    // Exact Tuist dashboard.pot entries 366 and 448 at 1b3d879d.
    let pots = [
        "#, elixir-autogen, elixir-format\nmsgid \"Kura disk claim lowered to %{claim}. %{count} running instance keeps its cache and evicts down to the new budget.\"\nmsgid_plural \"Kura disk claim lowered to %{claim}. %{count} running instances keep their caches and evict down to the new budget.\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n",
        "#, elixir-autogen, elixir-format\nmsgid \"%{share}%% of runs over %{days} days\"\nmsgstr \"\"\n",
        // Exact Tuist dashboard_projects.pot entry, ja unit 648 in run 51533777659.
        "#, elixir-autogen, elixir-format\nmsgid \"1 affected dependency\"\nmsgid_plural \"%{count} affected dependencies\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n",
        // Exact Tuist dashboard_projects.pot entry, pl unit 214 in run 51673989638.
        "#, elixir-autogen, elixir-format\nmsgid \"When flakiness rate %{symbol} %{threshold}% over %{window}\"\nmsgstr \"\"\n",
    ];
    let polish =
        "nplurals=3; plural=(n==1 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);";
    let japanese = "nplurals=1; plural=0;";
    let french = "nplurals=2; plural=(n > 1);";
    let arabic = "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);";
    let spanish = "nplurals=2; plural=(n != 1);";
    let counted = "خفّضت مطالبة قرص Kura إلى %{claim}. تحتفظ %{count} مشغّلات بذواكرها المؤقتة.";
    let uncounted = "خفّضت مطالبة قرص Kura إلى %{claim}. تحتفظ المشغّلة بذاكرتها المؤقتة.";
    let arabic_forms = |omitted: &[usize]| {
        (0..6)
            .map(|i| {
                if omitted.contains(&i) {
                    uncounted
                } else {
                    counted
                }
                .to_owned()
            })
            .collect::<Vec<_>>()
    };
    let one = "Reclamo de disco de Kura reducido a %{claim}. La instancia en ejecución conserva su caché.";
    let other =
        "Reclamo de disco de Kura reducido a %{claim}. %{count} instancias conservan sus cachés.";
    for (locale, forms, pot, msgstrs, valid) in [
        // zero, one and two each cover exactly one n and may omit %{count}.
        ("ar", arabic, 0, arabic_forms(&[0, 1, 2]), true),
        ("ar", arabic, 0, arabic_forms(&[3]), false),
        ("ar", arabic, 0, arabic_forms(&[5]), false),
        (
            "ar",
            arabic,
            0,
            {
                let mut forms = arabic_forms(&[]);
                forms[1] = "خفّضت مطالبة قرص Kura. تحتفظ المشغّلة بذاكرتها المؤقتة.".into();
                forms
            },
            false,
        ),
        ("es", spanish, 0, vec![one.into(), other.into()], true),
        ("es", spanish, 0, vec![other.into(), one.into()], false),
        // The reviewed es and ar translations of entry 448.
        (
            "es",
            spanish,
            1,
            vec!["%{share}%% de ejecuciones en los últimos %{days} días".into()],
            true,
        ),
        (
            "ar",
            arabic,
            1,
            vec!["%{share}%% من عمليات التشغيل خلال %{days} أيام".into()],
            true,
        ),
        (
            "es",
            spanish,
            1,
            vec!["%{share}% de ejecuciones en los últimos %{days} días".into()],
            false,
        ),
        (
            "es",
            spanish,
            1,
            vec!["%{share}%% de ejecuciones recientes".into()],
            false,
        ),
        // Forms that cover several n follow msgid_plural, whatever their index.
        (
            "ja",
            japanese,
            2,
            vec!["%{count} 件の影響を受ける依存関係".into()],
            true,
        ),
        (
            "ja",
            japanese,
            2,
            vec!["1 件の影響を受ける依存関係".into()],
            false,
        ),
        (
            "fr",
            french,
            2,
            vec![
                "%{count} dépendance affectée".into(),
                "%{count} dépendances affectées".into(),
            ],
            true,
        ),
        (
            "fr",
            french,
            2,
            vec![
                "1 dépendance affectée".into(),
                "%{count} dépendances affectées".into(),
            ],
            false,
        ),
        // A one-letter word after a source percentage is prose ("% w okresie"),
        // with or without a space before the sign; the first is Tuist's pl output.
        (
            "pl",
            polish,
            3,
            vec!["Gdy wskaźnik niestabilności %{symbol} %{threshold}% w okresie %{window}".into()],
            true,
        ),
        (
            "pl",
            polish,
            3,
            vec!["Gdy wskaźnik niestabilności %{symbol} %{threshold} % w okresie %{window}".into()],
            true,
        ),
        // Only after the value the source uses as a percentage.
        (
            "pl",
            polish,
            3,
            vec!["Gdy wskaźnik niestabilności %{symbol}% w okresie %{threshold} %{window}".into()],
            false,
        ),
        (
            "pl",
            polish,
            3,
            vec!["Gdy wskaźnik niestabilności %{symbol} % w okresie %{window}".into()],
            false,
        ),
        // A form for exactly n=1 may follow the singular or keep the count.
        (
            "es",
            spanish,
            2,
            vec![
                "1 dependencia afectada".into(),
                "%{count} dependencias afectadas".into(),
            ],
            true,
        ),
        (
            "es",
            spanish,
            2,
            vec![
                "%{count} dependencia afectada".into(),
                "%{count} dependencias afectadas".into(),
            ],
            true,
        ),
        (
            "es",
            spanish,
            2,
            vec![
                "1 dependencia afectada".into(),
                "Dependencias afectadas".into(),
            ],
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'dashboard.pot': '{locale}.po'}}\ntargets: [{locale}]\nretries: 0\n---\n"),
        );
        write(
            root.path(),
            "dashboard.pot",
            &format!("msgid \"\"\nmsgstr \"\"\n\n{}", pots[pot]),
        );
        let existing =
            format!("msgid \"\"\nmsgstr \"Language: {locale}\\nPlural-Forms: {forms}\\n\"\n");
        write(root.path(), &format!("{locale}.po"), &existing);
        let expected = msgstrs.clone();
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    let entry = &mut catalog.entries[0];
                    if entry.msgid_plural.is_some() {
                        entry.msgstr_plural = msgstrs.clone();
                    } else {
                        entry.msgstr = Some(msgstrs[0].clone());
                    }
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let output = fs::read_to_string(root.path().join(format!("{locale}.po"))).unwrap();
        if valid {
            success(result);
            let entry = rspolib::pofile(output.as_str()).unwrap().entries[0].clone();
            if entry.msgid_plural.is_some() {
                assert_eq!(entry.msgstr_plural, expected);
            } else {
                assert_eq!(entry.msgstr.unwrap(), expected[0]);
            }
        } else {
            assert!(!result.status.success(), "accepted {locale} {expected:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("protected tokens"));
            assert_eq!(output, existing);
        }
    }
}

#[test]
fn malformed_po_responses_fail_validation_without_killing_workers() {
    // rspolib panicked on these shapes; one reached Tuist's dashboard.po run.
    let malformed = [
        "msgid \"\"\nmsgstr \"Language: de\\n\"\n\nmsgid \"Hello\"\nmsgstr \"Hallo\"\nmsgstr \"Hallo\"\n",
        "msgid \"\"\nmsgstr \"Language: de\\n\"\n\nmsgid \"Hello\"\nmsgstr \"Hallo\"\nmsgstr[0] \"Hallo\"\n",
        "msgid \"\"\nmsgstr \"Language: de\\n\"\n\nmsgstr \"Hallo\"\n",
    ];
    for bad in malformed {
        for retries in [1, 0] {
            let root = TempDir::new().unwrap();
            write(
                root.path(),
                "L10N.md",
                &format!("---\nsources: {{'a.pot': 'a-de.po', 'b.pot': 'b-de.po'}}\ntargets: [de]\nretries: {retries}\n---\n"),
            );
            for name in ["a", "b"] {
                write(
                    root.path(),
                    &format!("{name}.pot"),
                    "msgid \"\"\nmsgstr \"\"\n\nmsgid \"Hello\"\nmsgstr \"\"\n",
                );
            }
            let provider = Provider::new(move |units, index| {
                units
                    .iter()
                    .map(|unit| {
                        // The first response for a.pot is malformed.
                        if index == 0 || (retries == 0 && unit.contains("Hello") && index < 2) {
                            return bad.to_owned();
                        }
                        let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                        catalog.metadata.insert("Language".into(), "de".into());
                        for entry in &mut catalog.entries {
                            entry.msgstr = Some("Hallo".into());
                        }
                        catalog.to_string()
                    })
                    .collect()
            });
            let result = run(root.path(), Some(&provider), &["translate", "--jobs", "2"]);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(!stderr.contains("translation worker panicked"), "{stderr}");
            assert_ne!(result.status.code(), Some(101), "{stderr}");
            if retries == 1 {
                success(result);
                for name in ["a", "b"] {
                    let output =
                        fs::read_to_string(root.path().join(format!("{name}-de.po"))).unwrap();
                    assert!(output.contains("msgstr \"Hallo\""), "{output}");
                }
            } else {
                assert_eq!(result.status.code(), Some(1), "{stderr}");
                assert!(stderr.contains("malformed PO catalog"), "{stderr}");
                assert!(stderr.contains("invalid translation unit 1"), "{stderr}");
                // A malformed response is never staged as a draft or written.
                let written = ["a", "b"]
                    .iter()
                    .filter(|name| root.path().join(format!("{name}-de.po")).exists())
                    .count();
                assert!(written < 2);
                for draft in fs::read_dir(root.path().join(".l10n/resume"))
                    .into_iter()
                    .flatten()
                {
                    let text = fs::read_to_string(draft.unwrap().path()).unwrap();
                    assert!(!text.contains("msgstr \\\"Hallo\\\"\\nmsgstr"), "{text}");
                }
            }
        }
    }
}

#[test]
fn duplicate_markdown_unit_keys_persist_context_safe_cache_values() {
    // Mirrors Tuist's projects/dependencies.md units 140 and 142: the same
    // source phrase appears inside strong emphasis and inside a heading.
    let bold_first = "- **Defining your own macro** as part of your project.\n\n### Defining your own macro {#defining-your-own-macro}\n";
    let heading_first = "### Defining your own macro {#defining-your-own-macro}\n\n- **Defining your own macro** as part of your project.\n";
    let replay_without_credentials = |root: &Path, url: &str| {
        success(
            Command::new(env!("CARGO_BIN_EXE_l10n"))
                .args(["-C", root.to_str().unwrap(), "translate"])
                .env("L10N_API_URL", url)
                .env_remove("L10N_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .env_remove("GITHUB_OUTPUT")
                .env("STRUO_CACHE_PROVIDER", "local")
                .output()
                .unwrap(),
        )
    };
    for (order, source) in [("bold-first", bold_first), ("heading-first", heading_first)] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dependencies.md': 'ko.md'}\ntargets: [ko]\nretries: 2\n---\n",
        );
        write(root.path(), "dependencies.md", source);
        let provider = Provider::new(move |units, call| {
            let mut seen = 0usize;
            units
                .iter()
                .map(|unit| {
                    if unit == "Defining your own macro" {
                        seen += 1;
                        // Call 0 returns a trailing-space heading translation on one
                        // occurrence and a clean emphasis-safe translation on the other.
                        let trailing = call == 0
                            && ((order == "bold-first" && seen == 2)
                                || (order == "heading-first" && seen == 1));
                        if trailing {
                            "직접 매크로 정의하기. ".into()
                        } else {
                            "직접 매크로 정의하기".into()
                        }
                    } else {
                        unit.replace("as part of your project.", "프로젝트의 일부로.")
                    }
                })
                .collect()
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(provider.count(), 1, "{order}");

        // Remove output and lock so the next run must replay strictly from unit memory
        // without provider credentials.
        fs::remove_file(root.path().join("ko.md")).unwrap();
        fs::remove_file(root.path().join(".10n/dependencies.md/ko.lock")).unwrap();
        let replay = replay_without_credentials(root.path(), &provider.url);
        assert_eq!(replay["translated_units"], 0, "{order}");
        assert_eq!(replay["cached_units"], 3, "{order}");
        assert_eq!(provider.count(), 1, "{order}");
        let output = fs::read_to_string(root.path().join("ko.md")).unwrap();
        assert!(output.contains("**직접 매크로 정의하기**"), "{output}");
        assert!(
            output.contains("### 직접 매크로 정의하기 {#defining-your-own-macro}"),
            "{output}"
        );

        // Now poison the cached key with a trailing-space translation (valid in
        // the heading, invalid in strong emphasis), remove output/lock, and
        // confirm one repair permanently replaces the poisoned cache entry.
        let mut poisoned = false;
        for entry in fs::read_dir(root.path().join(".l10n/cache")).unwrap() {
            let path = entry.unwrap().path();
            if fs::read_to_string(&path).unwrap() == "\"직접 매크로 정의하기\"" {
                fs::write(&path, "\"직접 매크로 정의하기. \"").unwrap();
                poisoned = true;
            }
        }
        assert!(poisoned, "{order}");
        fs::remove_file(root.path().join("ko.md")).unwrap();
        fs::remove_file(root.path().join(".10n/dependencies.md/ko.lock")).unwrap();
        success(run(root.path(), Some(&provider), &["translate"]));
        assert_eq!(provider.count(), 2, "{order}");

        fs::remove_file(root.path().join("ko.md")).unwrap();
        fs::remove_file(root.path().join(".10n/dependencies.md/ko.lock")).unwrap();
        let zero_call = replay_without_credentials(root.path(), &provider.url);
        assert_eq!(zero_call["translated_units"], 0, "{order}");
        assert_eq!(zero_call["cached_units"], 3, "{order}");
        assert_eq!(provider.count(), 2, "{order}");

        // Negative control: returning a trailing-space translation for the bold
        // unit must still fail Markdown structure validation.
        fs::remove_file(root.path().join("ko.md")).unwrap();
        fs::remove_file(root.path().join(".10n/dependencies.md/ko.lock")).unwrap();
        fs::remove_dir_all(root.path().join(".l10n")).unwrap();
        let invalid = Provider::new(|units, _| {
            units
                .iter()
                .map(|unit| {
                    if unit == "Defining your own macro" {
                        "직접 매크로 정의하기. ".into()
                    } else {
                        unit.clone()
                    }
                })
                .collect()
        });
        let rejected = run(root.path(), Some(&invalid), &["translate"]);
        assert!(!rejected.status.success(), "{order}");
        assert!(
            String::from_utf8_lossy(&rejected.stderr)
                .contains("translation changed Markdown structure, code, or markup"),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        assert!(!root.path().join("ko.md").exists());
    }
}

#[test]
fn gettext_unusable_legacy_plural_forms_allows_repair_while_keeping_strict_validation() {
    // Mirrors Tuist's Cantonese dashboard.po, whose existing header has
    // "Language: yue_Hant\n...Plural-Forms: \n" alongside plural POT entries.
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/components/previews/app_preview.ex:24
#, elixir-autogen, elixir-format
msgid "%{app_name} icon"
msgstr ""

#: lib/tuist_web/live/ops_account_live.ex:1269
#, elixir-autogen, elixir-format
msgid "Kura disk claim lowered to %{claim}. %{count} running instance keeps its cache and evicts down to the new budget."
msgid_plural "Kura disk claim lowered to %{claim}. %{count} running instances keep their caches and evict down to the new budget."
msgstr[0] ""
msgstr[1] ""

#: lib/tuist_web/live/ops_account_live.ex:1284
#, elixir-autogen, elixir-format
msgid "Kura disk claim raised to %{claim}. Up to %{count} running instance rebuilds its volumes, one replica at a time behind the standby that keeps serving."
msgid_plural "Kura disk claim raised to %{claim}. Up to %{count} running instances rebuild their volumes, one replica at a time behind the standby that keeps serving."
msgstr[0] ""
msgstr[1] ""
"#;
    let yue_forms = "nplurals=1; plural=0;";
    let es_forms = "nplurals=2; plural=(n != 1);";
    // (existing_plural_forms, plural1_forms, plural1_count, plural2_forms, plural2_count, expected_forms, expected_count, expected_error)
    for (
        existing_forms,
        p1_forms,
        p1_count,
        p2_forms,
        p2_count,
        expected_forms,
        expected_count,
        expected_error,
    ) in [
        // Legacy empty, non-numeric, or zero nplurals Plural-Forms allows
        // provider repair while keeping valid Language pinned and tolerating
        // empty Plural-Forms on singular units (such as resumed 0.1.37 drafts).
        (
            "",
            Some(yue_forms),
            1,
            Some(yue_forms),
            1,
            yue_forms,
            1,
            None,
        ),
        (
            "invalid",
            Some(yue_forms),
            1,
            Some(yue_forms),
            1,
            yue_forms,
            1,
            None,
        ),
        (
            "nplurals=0; plural=0;",
            Some(yue_forms),
            1,
            Some(yue_forms),
            1,
            yue_forms,
            1,
            None,
        ),
        // Valid existing Plural-Forms remains strictly pinned: provider omitting
        // the header inherits it, while downgrading nplurals=2 to nplurals=1 fails.
        (es_forms, None, 2, None, 2, es_forms, 2, None),
        (
            es_forms,
            Some(yue_forms),
            1,
            Some(yue_forms),
            1,
            es_forms,
            2,
            Some("gettext plural count mismatch"),
        ),
        // When legacy Plural-Forms is empty on a known locale (yue_Hant),
        // omitting or blanking Plural-Forms falls back to the locale's CLDR
        // cardinal rule (nplurals=1; plural=0;), while present-but-wrong
        // headers and wrong msgstr[] counts stay strictly rejected.
        ("", None, 1, None, 1, yue_forms, 1, None),
        ("", Some(""), 1, Some("   "), 1, yue_forms, 1, None),
        // Equivalent Plural-Forms formatting across explicit and fallback units agrees,
        // keeping the first explicit plural unit's valid header.
        (
            "",
            Some("nplurals=1; plural=0"),
            1,
            None,
            1,
            "nplurals=1; plural=0",
            1,
            None,
        ),
        // Negative controls when legacy Plural-Forms is empty:
        // 1. Provider omits Plural-Forms but returns the wrong msgstr[] count for yue_Hant.
        (
            "",
            None,
            2,
            None,
            2,
            yue_forms,
            1,
            Some("gettext plural count mismatch"),
        ),
        // 2. Provider supplies a present-but-malformed Plural-Forms header.
        (
            "",
            Some("invalid"),
            1,
            Some("invalid"),
            1,
            yue_forms,
            1,
            Some("plural catalog requires a Plural-Forms header"),
        ),
        // 3. Provider supplies zero nplurals.
        (
            "",
            Some("nplurals=0; plural=0;"),
            1,
            Some("nplurals=0; plural=0;"),
            1,
            yue_forms,
            1,
            Some("gettext plural count mismatch"),
        ),
        // 4. Provider supplies numeric Plural-Forms with the wrong msgstr[] count.
        (
            "",
            Some(es_forms),
            1,
            Some(es_forms),
            1,
            es_forms,
            2,
            Some("gettext plural count mismatch"),
        ),
        // 5. Provider returns conflicting numeric Plural-Forms across plural units.
        (
            "",
            Some(yue_forms),
            1,
            Some(es_forms),
            2,
            yue_forms,
            1,
            Some("gettext subcatalog headers disagree on Plural-Forms"),
        ),
        // 6. Provider returns conflicting rules with the same nplurals across plural units.
        (
            "",
            Some("nplurals=2; plural=(n != 1);"),
            2,
            Some("nplurals=2; plural=(n > 1);"),
            2,
            es_forms,
            2,
            Some("gettext subcatalog headers disagree on Plural-Forms"),
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard.pot", pot);
        let existing = format!(
            "msgid \"\"\nmsgstr \"Language: yue_Hant\\nMIME-Version: 1.0\\nContent-Type: text/plain; charset=UTF-8\\nContent-Transfer-Encoding: 8bit\\nPlural-Forms: {existing_forms}\\n\"\n"
        );
        write(root.path(), "yue_Hant.po", &existing);
        let provider = Provider::new(move |units, _| {
            let mut plural_index = 0usize;
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog.metadata.clear();
                    // Deliberately return a wrong Language to verify valid
                    // existing Language stays pinned.
                    catalog.metadata.insert("Language".into(), "fr".into());
                    for entry in &mut catalog.entries {
                        if let Some(plural) = entry.msgid_plural.clone() {
                            plural_index += 1;
                            let (forms, count) = if plural_index == 1 {
                                (p1_forms, p1_count)
                            } else {
                                (p2_forms, p2_count)
                            };
                            if let Some(forms) = forms {
                                catalog
                                    .metadata
                                    .insert("Plural-Forms".into(), forms.to_owned());
                            }
                            entry.msgstr_plural = (0..count)
                                .map(|i| {
                                    if i == 0 {
                                        entry.msgid.clone()
                                    } else {
                                        plural.clone()
                                    }
                                })
                                .collect();
                        } else if !entry.msgid.is_empty() {
                            // Resumed singular drafts from 0.1.37 carried empty Plural-Forms.
                            catalog.metadata.insert("Plural-Forms".into(), "".into());
                            entry.msgstr = Some(entry.msgid.replace("icon", "圖示"));
                        }
                    }
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let output = fs::read_to_string(root.path().join("yue_Hant.po")).unwrap();
        if let Some(error) = expected_error {
            assert!(
                !result.status.success(),
                "accepted case existing={existing_forms:?} p1={p1_forms:?}/{p1_count} p2={p2_forms:?}/{p2_count}"
            );
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(stderr.contains(error), "expected {error:?}, got: {stderr}");
            assert_eq!(output, existing);
        } else {
            success(result);
            let catalog = rspolib::pofile(output.as_str()).unwrap();
            assert_eq!(catalog.metadata["Language"], "yue_Hant");
            assert_eq!(catalog.metadata["Plural-Forms"], expected_forms);
            assert_eq!(catalog.entries[1].msgstr_plural.len(), expected_count);
            assert_eq!(catalog.entries[2].msgstr_plural.len(), expected_count);
            // Credential-free unchanged rerun skips with zero provider calls.
            let calls = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .env("STRUO_CACHE_PROVIDER", "local")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), calls);
        }
    }
}

#[test]
fn gettext_reference_churn_preserves_drafts_memory_legacy_recovery_and_strict_validation() {
    // Exact shape from Tuist commits f60744df -> 5ef6f183 where only line numbers
    // shifted in server/priv/gettext/dashboard.pot.
    let make_pot = |l1: u32, l2: u32, l3: u32, file: &str, msg2: &str| {
        format!(
            r#"msgid ""
msgstr ""

#: lib/tuist_web/live/{file}:{l1}
#: lib/tuist_web/live/{file}:{l2}
#: lib/tuist_web/live/pulse_live.ex:632
#, elixir-autogen, elixir-format
msgid "No data"
msgstr ""

#: lib/tuist_web/components/reapi_cache_outputs.ex:171
#: lib/tuist_web/live/{file}:{l3}
#, elixir-autogen, elixir-format
msgid "{msg2}"
msgstr ""
"#
        )
    };
    fn serialize_po(catalog: &rspolib::POFile) -> String {
        let mut header = catalog.clone();
        header.entries.clear();
        let mut s = header.to_string();
        for entry in &catalog.entries {
            s.push('\n');
            s.push_str(&entry.to_string_with_wrapwidth(usize::MAX));
        }
        s
    }
    let translate_unit = |unit: &str, fail_all_results: bool| {
        let mut catalog = rspolib::pofile(unit).unwrap();
        catalog
            .metadata
            .insert("Language".into(), "yue_Hant".into());
        catalog
            .metadata
            .insert("Plural-Forms".into(), "nplurals=1; plural=0;".into());
        for entry in &mut catalog.entries {
            if entry.msgid == "No data" {
                entry.msgstr = Some("冇資料".into());
            } else if entry.msgid == "All results" {
                entry.msgstr = Some(if fail_all_results {
                    "".into()
                } else {
                    "所有結果".into()
                });
            } else if entry.msgid == "Every result" {
                entry.msgstr = Some("每個結果".into());
            }
        }
        serialize_po(&catalog)
    };

    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'dashboard.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
    );
    write(
        root.path(),
        "dashboard.pot",
        &make_pot(279, 320, 344, "mix_build_live.ex", "All results"),
    );

    // 1. Draft recovery across reference-line-only churn:
    // Run 1 stages "No data" (unit 1) into .l10n/resume and fails on unit 2.
    let provider = Provider::new(move |units, call| {
        units.iter().map(|u| translate_unit(u, call == 0)).collect()
    });
    let failed = run(root.path(), Some(&provider), &["translate"]);
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("1/2 units staged"),
        "stderr: {}",
        String::from_utf8_lossy(&failed.stderr)
    );

    // Shift ONLY source line numbers (+2, matching f60744df -> 5ef6f183).
    let pot_shifted = make_pot(281, 322, 346, "mix_build_live.ex", "All results");
    write(root.path(), "dashboard.pot", &pot_shifted);
    let resumed = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(resumed["resumed_units"], 1);
    assert_eq!(resumed["translated_units"], 1);
    let second_request = provider.requests.lock().unwrap()[1]["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!second_request.contains("No data"));
    assert!(second_request.contains("All results"));
    let po_after_draft = fs::read_to_string(root.path().join("yue_Hant.po")).unwrap();
    assert!(po_after_draft.contains("mix_build_live.ex:281"));
    assert!(po_after_draft.contains("mix_build_live.ex:322"));
    assert!(po_after_draft.contains("mix_build_live.ex:346"));
    assert!(!po_after_draft.contains("mix_build_live.ex:279"));

    // Save the lock tree so we can also construct an exact 0.1.37 legacy snapshot below.
    let lock_after_draft: Value = serde_json::from_str(
        &fs::read_to_string(root.path().join(".10n/dashboard.pot/yue_Hant.lock")).unwrap(),
    )
    .unwrap();

    // 2. Translation memory recovery across reference-line-only churn with ZERO provider calls:
    // Remove output and lock (keeping .l10n/cache), shift line numbers again, and replay without credentials.
    fs::remove_dir_all(root.path().join(".10n")).unwrap();
    fs::remove_file(root.path().join("yue_Hant.po")).unwrap();
    let pot_shifted_again = make_pot(500, 541, 600, "mix_build_live.ex", "All results");
    write(root.path(), "dashboard.pot", &pot_shifted_again);
    let calls_before = provider.count();
    let memory_replay = success(
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .args(["-C", root.path().to_str().unwrap(), "translate"])
            .env("L10N_API_URL", &provider.url)
            .env_remove("L10N_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GITHUB_OUTPUT")
            .env("STRUO_CACHE_PROVIDER", "local")
            .output()
            .unwrap(),
    );
    assert_eq!(memory_replay["translated_units"], 0);
    assert_eq!(memory_replay["cached_units"], 2);
    assert_eq!(memory_replay["resumed_units"], 0);
    assert_eq!(provider.count(), calls_before);
    let po_after_memory = fs::read_to_string(root.path().join("yue_Hant.po")).unwrap();
    assert!(po_after_memory.contains("mix_build_live.ex:500"));
    assert!(po_after_memory.contains("mix_build_live.ex:541"));
    assert!(po_after_memory.contains("mix_build_live.ex:600"));
    assert!(!po_after_memory.contains("mix_build_live.ex:281"));

    // 3. Manual locks are preserved across line-number-only churn and enforced on meaningful changes.
    let manual_po = po_after_memory.replace("冇資料", "手動資料");
    write(root.path(), "yue_Hant.po", &manual_po);
    write(
        root.path(),
        "dashboard.pot",
        &make_pot(700, 741, 800, "mix_build_live.ex", "All results"),
    );
    let manual_skip = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(manual_skip["skipped"], 1);
    assert_eq!(manual_skip["changed"], json!([]));
    assert_eq!(provider.count(), calls_before);
    assert_eq!(
        fs::read_to_string(root.path().join("yue_Hant.po")).unwrap(),
        manual_po
    );
    write(
        root.path(),
        "dashboard.pot",
        &make_pot(700, 741, 800, "mix_build_live.ex", "Every result"),
    );
    let manual_conflict = run(root.path(), Some(&provider), &["translate"]);
    assert!(!manual_conflict.status.success());
    assert!(String::from_utf8_lossy(&manual_conflict.stderr)
        .contains("has manual changes and stale inputs; reconcile it before translating"));

    // 4. Negative controls: meaningful text change and occurrence file-path change must re-translate.
    fs::remove_dir_all(root.path().join(".10n")).unwrap();
    fs::remove_file(root.path().join("yue_Hant.po")).unwrap();
    let changed_text = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(changed_text["cached_units"], 1);
    assert_eq!(changed_text["translated_units"], 1);
    assert_eq!(provider.count(), calls_before + 1);

    fs::remove_dir_all(root.path().join(".10n")).unwrap();
    fs::remove_file(root.path().join("yue_Hant.po")).unwrap();
    write(
        root.path(),
        "dashboard.pot",
        &make_pot(700, 741, 800, "other_live.ex", "All results"),
    );
    let changed_path = success(run(root.path(), Some(&provider), &["translate"]));
    assert_eq!(changed_path["cached_units"], 0);
    assert_eq!(changed_path["translated_units"], 2);
    assert_eq!(provider.count(), calls_before + 2);

    // 5. Existing 0.1.37 stored recovery compatibility: raw unit keys in .l10n/cache
    // and raw resume draft in .l10n/resume still recover with zero provider calls.
    let legacy = TempDir::new().unwrap();
    write(
        legacy.path(),
        "L10N.md",
        "---\nsources: {'dashboard.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
    );
    write(legacy.path(), "dashboard.pot", &pot_shifted);
    let raw_catalog = rspolib::pofile(pot_shifted.as_str()).unwrap();
    let raw_units = raw_catalog
        .entries
        .iter()
        .map(|entry| {
            let mut header = raw_catalog.clone();
            header.entries.clear();
            let mut s = header.to_string();
            s.push('\n');
            s.push_str(&entry.to_string_with_wrapwidth(usize::MAX));
            s
        })
        .collect::<Vec<_>>();
    let prompt = provider.requests.lock().unwrap()[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let model = provider.requests.lock().unwrap()[0]["model"]
        .as_str()
        .unwrap()
        .to_owned();
    let raw_keys = raw_units
        .iter()
        .map(|unit| {
            blake3::hash(
                &serde_json::to_vec(&json!([
                    "l10n-unit",
                    1u32,
                    &provider.url,
                    &model,
                    &prompt,
                    unit
                ]))
                .unwrap(),
            )
            .to_hex()
            .to_string()
        })
        .collect::<Vec<_>>();
    // Seed unit 0 in legacy .l10n/cache/<raw_key>.json and unit 1 in legacy .l10n/resume/<raw_resume_key>.json.
    write(
        legacy.path(),
        &format!(".l10n/cache/{}.json", raw_keys[0]),
        &serde_json::to_string(&translate_unit(&raw_units[0], false)).unwrap(),
    );
    let legacy_resume_key = blake3::hash(
        &serde_json::to_vec(&json!([
            "l10n-resume",
            &lock_after_draft["hash_tree"],
            &raw_keys
        ]))
        .unwrap(),
    )
    .to_hex()
    .to_string();
    let legacy_resume_rel = format!(".l10n/resume/{legacy_resume_key}.json");
    write(
        legacy.path(),
        &legacy_resume_rel,
        &serde_json::to_string(&json!([Value::Null, translate_unit(&raw_units[1], false)]))
            .unwrap(),
    );
    let calls_before_legacy = provider.count();
    let legacy_summary = success(
        Command::new(env!("CARGO_BIN_EXE_l10n"))
            .args(["-C", legacy.path().to_str().unwrap(), "translate"])
            .env("L10N_API_URL", &provider.url)
            .env_remove("L10N_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GITHUB_OUTPUT")
            .env("STRUO_CACHE_PROVIDER", "local")
            .output()
            .unwrap(),
    );
    assert_eq!(legacy_summary["translated_units"], 0);
    assert_eq!(legacy_summary["cached_units"], 1);
    assert_eq!(legacy_summary["resumed_units"], 1);
    assert_eq!(provider.count(), calls_before_legacy);
    assert!(!legacy.path().join(&legacy_resume_rel).exists());
    let legacy_po = fs::read_to_string(legacy.path().join("yue_Hant.po")).unwrap();
    assert!(legacy_po.contains("mix_build_live.ex:281"));
    assert!(legacy_po.contains("mix_build_live.ex:346"));

    // 6. References are source metadata: dropped, renamed or garbled `#:` lines in a
    // reply are replaced by the source's, never written.
    for corruption in ["drop", "rename", "non_numeric"] {
        let bad_root = TempDir::new().unwrap();
        write(
            bad_root.path(),
            "L10N.md",
            "---\nsources: {'dashboard.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
        );
        write(bad_root.path(), "dashboard.pot", &pot_shifted);
        let bad_provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog
                        .metadata
                        .insert("Language".into(), "yue_Hant".into());
                    catalog
                        .metadata
                        .insert("Plural-Forms".into(), "nplurals=1; plural=0;".into());
                    for entry in &mut catalog.entries {
                        entry.msgstr = Some("翻譯".into());
                        match corruption {
                            "drop" => entry.occurrences.clear(),
                            "rename" => entry.occurrences[0].0 = "lib/wrong.ex".into(),
                            "non_numeric" => entry.occurrences[0].1 = "bad".into(),
                            _ => unreachable!(),
                        }
                    }
                    serialize_po(&catalog)
                })
                .collect()
        });
        success(run(bad_root.path(), Some(&bad_provider), &["translate"]));
        let written = fs::read_to_string(bad_root.path().join("yue_Hant.po")).unwrap();
        let entry = rspolib::pofile(written.as_str()).unwrap().entries[0].clone();
        let source = rspolib::pofile(pot_shifted.as_str()).unwrap().entries[0].clone();
        assert_eq!(entry.occurrences, source.occurrences, "{corruption}");
        assert_eq!(entry.msgstr.as_deref(), Some("翻譯"));
    }
}

#[test]
fn prose_prefix_zero_percentages_preserve_printf_tokens() {
    // Exact unit 35 of Tuist's server/priv/docs/en/guides/features/test-code-coverage/struo.md
    // at bd8fa62bed0513e45250647ae6a55e7a78bbff18. Historical hosted Turkish candidate bodies
    // were not retained; these constructed Turkish translations reproduce the deterministic
    // "%0 <word>" validator failure alongside postfix, nonzero prefix, and printf controls.
    let struo_unit35 = "For LLVM-based collectors (Rust), each file's functions with their first line, call count and covered lines. Names are demangled and a generic function counts once however many types it was instantiated with, as in `tuist cargo test`. A function no test called still appears, at 0%.";
    let tr_prefix = "LLVM tabanlı toplayıcılar (Rust) için, her dosyanın işlevleri ilk satırları, çağrı sayıları ve kapsanan satırlarıyla birlikte gösterilir. Adlar çözümlenir ve bir genel işlev kaç türle örneklendirilmiş olursa olsun `tuist cargo test` komutunda olduğu gibi bir kez sayılır. Hiçbir testin çağırmadığı bir işlev yine de ";
    for (input, output, valid) in [
        // Exact struo.md unit 35 with natural Turkish prefix %0 prose (including
        // words starting with printf length-modifier letters h/l and spaced "% 0").
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 olarak görünür."),
            true,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 ile görünür."),
            true,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 değildir."),
            true,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 hedef olarak görünür."),
            true,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 listede görünür."),
            true,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}% 0 olarak görünür."),
            true,
        ),
        // Ordinary postfix percentages and nonzero prefix percentages stay valid.
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}0% olarak görünür."),
            true,
        ),
        (
            "Coverage starts at 0%, reaches 50% of targets, and caps at 100%.".into(),
            "Kapsam %0 ile başlar, hedeflerin %50 kadarını kapsar ve %100 olarak sınırlanır."
                .into(),
            true,
        ),
        // Mixed prose 0% with distinct genuine printf conversions: valid only when
        // every printf token is preserved verbatim.
        (
            "Appears at 0%. Formats: %d %s %04d %.2f".into(),
            "%0 olarak görünür. Biçimler: %d %s %04d %.2f".into(),
            true,
        ),
        (
            "Appears at 0%. Formats: %d %s %04d %.2f".into(),
            "%0 olarak görünür. Biçimler: %s %04d %.2f".into(),
            false,
        ),
        (
            "Appears at 0%. Formats: %d %s %04d %.2f".into(),
            "%0 olarak görünür. Biçimler: %d %s %4d %.2f".into(),
            false,
        ),
        // Genuine printf negative controls on a source with prose 0%:
        // no space (%0d/%04d/%0s/%0ld/%0hd/%0.2f/%0@), extra flags/width (%0 4d/%0 +d/%0 #x),
        // or doubled percent (%%0) must all be rejected.
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0d görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%04d görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0s görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0ld görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0hd görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0.2f görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0@ görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 4d görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 +d görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%0 #x görünür."),
            false,
        ),
        (
            struo_unit35.to_owned(),
            format!("{tr_prefix}%%0 olarak görünür."),
            false,
        ),
        // Mutated inline code alongside valid Turkish %0 prose is still rejected.
        (
            struo_unit35.to_owned(),
            format!(
                "{}%0 olarak görünür.",
                tr_prefix.replace("`tuist cargo test`", "`cargo test`")
            ),
            false,
        ),
        // Source without prose 0% (no percentage, different percentage, or 0% only inside code)
        // must not accept "%0 olarak".
        (
            "Threshold: 50% unless set.".into(),
            "Eşik ayarlanmazsa %0 olarak kalır.".into(),
            false,
        ),
        (
            "Use `0%` in code.".into(),
            "Kodda `0%` kullanın ve %0 olarak görünür.".into(),
            false,
        ),
        // Mid-token digit before %0 must not be disambiguated as a prefix percentage.
        (
            "Appears at 0%.".into(),
            "50%0 olarak görünür.".into(),
            false,
        ),
        // Ambiguity safeguards when source mixes prose 0% with printf %0 d / %0d:
        // "0" stays ambiguous so prose cannot mask or replace the printf placeholder.
        (
            "Appears at 0%. Format: %0 d".into(),
            "%0 olarak görünür.".into(),
            false,
        ),
        (
            "Appears at 0%. Format: %0 d".into(),
            "0% olarak görünür. Biçim: %0 d".into(),
            true,
        ),
        (
            "Appears at 0%. Format: %0d".into(),
            "%0 olarak görünür.".into(),
            false,
        ),
        ("Format: %0 d".into(), "Biçim: %0 o".into(), false),
        ("Format: %0 d".into(), "Biçim: %0 d".into(), true),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'struo.md': 'tr.md'}\ntargets: [tr]\nretries: 0\n---\n",
        );
        write(root.path(), "struo.md", &format!("{input}\n"));
        let expected = output.clone();
        let provider = Provider::new(move |units, _| {
            assert_eq!(units.len(), 1);
            vec![output.clone()]
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if valid {
            success(result);
            assert_eq!(
                fs::read_to_string(root.path().join("tr.md")).unwrap(),
                format!("{expected}\n")
            );
            let calls = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .env("STRUO_CACHE_PROVIDER", "local")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), calls);
        } else {
            assert!(
                !result.status.success(),
                "accepted invalid case: {input} -> {expected}"
            );
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("protected tokens"),
                "stderr: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(!root.path().join("tr.md").exists());
        }
    }
}

#[test]
fn literal_protocol_prefix_with_punctuation_preserves_url_protection() {
    // Exact entry 195 from Tuist's server/priv/gettext/dashboard_account.pot at
    // 9b3b6ba3f6cec053fa80932cd09ad97f8826ce40. Historical hosted Arabic candidate
    // bodies were not retained; these constructed translations reproduce the
    // deterministic phantom-URL failure on sentence punctuation after "https://".
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/authentication_settings_live.html.heex:742
#, elixir-autogen, elixir-format
msgid "Your Okta organization URL without the https:// prefix."
msgstr ""
"#;
    for (msgstr, valid) in [
        // Bare protocol prefix and natural sentence/wrapper punctuation pass.
        ("عنوان مؤسسة Okta بدون البادئة https://", true),
        ("عنوان مؤسسة Okta بدون البادئة https://.", true),
        ("عنوان مؤسسة Okta بدون البادئة https://،", true),
        ("عنوان مؤسسة Okta بدون البادئة https://؛", true),
        ("عنوان مؤسسة Okta بدون البادئة (https://).", true),
        ("عنوان مؤسسة Okta بدون البادئة «https://».", true),
        ("عنوان مؤسسة Okta بدون البادئة http:// و https://.", true),
        // Negative controls: real URLs, malformed host/path URLs, inline code,
        // and placeholders must still be rejected.
        ("عنوان مؤسسة Okta بدون البادئة https://evil.example", false),
        ("عنوان مؤسسة Okta بدون البادئة http://127.0.0.1:8080", false),
        ("عنوان مؤسسة Okta بدون البادئة http://[::1]:8080/api", false),
        ("عنوان مؤسسة Okta بدون البادئة https://مثال.إختبار", false),
        ("عنوان مؤسسة Okta بدون البادئة https://.evil.example", false),
        ("عنوان مؤسسة Okta بدون البادئة https:///evil", false),
        ("عنوان مؤسسة Okta بدون البادئة https://@evil.example", false),
        ("عنوان مؤسسة Okta بدون البادئة `https://`.", false),
        ("عنوان مؤسسة Okta بدون البادئة https://%{host}.", false),
        ("عنوان مؤسسة Okta بدون البادئة {prefix}.", false),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_account.pot': 'ar.po'}\ntargets: [ar]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard_account.pot", pot);
        let reply = msgstr.to_owned();
        let provider = Provider::new(move |units, _| {
            assert_eq!(units.len(), 1);
            let mut catalog = rspolib::pofile(units[0].as_str()).unwrap();
            catalog.metadata.insert("Language".into(), "ar".into());
            catalog.metadata.insert(
                "Plural-Forms".into(),
                "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);".into(),
            );
            catalog.entries[0].msgstr = Some(reply.clone());
            let mut header = catalog.clone();
            header.entries.clear();
            let mut s = header.to_string();
            s.push('\n');
            s.push_str(&catalog.entries[0].to_string_with_wrapwidth(usize::MAX));
            vec![s]
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if valid {
            success(result);
            let output = fs::read_to_string(root.path().join("ar.po")).unwrap();
            let catalog = rspolib::pofile(output.as_str()).unwrap();
            assert_eq!(catalog.entries[0].msgstr.as_deref(), Some(msgstr));
            let calls = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .env("STRUO_CACHE_PROVIDER", "local")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), calls);
        } else {
            assert!(
                !result.status.success(),
                "accepted invalid msgstr: {msgstr}"
            );
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("protected tokens"),
                "stderr for {msgstr}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(!root.path().join("ar.po").exists());
        }
    }

    // Markdown: bare protocol prefix in parentheses/punctuation is not turned into
    // a broken autolink, while dropping or mutating a real URL stays rejected.
    let md_root = TempDir::new().unwrap();
    write(
        md_root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'ar.md'}\ntargets: [ar]\nretries: 0\n---\n",
    );
    write(
        md_root.path(),
        "source.md",
        "Enter the host without (https://).\n\nVisit https://okta.example.com and https://مثال.إختبار/مسار now.\n",
    );
    let md_provider = Provider::new(|units, _| {
        assert_eq!(
            units,
            [
                "Enter the host without (https://).",
                "Visit <https://okta.example.com> and <https://مثال.إختبار/مسار> now."
            ]
        );
        vec![
            "أدخل المضيف بدون (https://).".into(),
            "تفضل بزيارة <https://okta.example.com> و <https://مثال.إختبار/مسار> الآن.".into(),
        ]
    });
    success(run(md_root.path(), Some(&md_provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(md_root.path().join("ar.md")).unwrap(),
        "أدخل المضيف بدون (https://).\n\nتفضل بزيارة <https://okta.example.com> و <https://مثال.إختبار/مسار> الآن.\n"
    );

    // Dropping a real URL down to "https://." fails validation.
    let drop_root = TempDir::new().unwrap();
    write(
        drop_root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'ar.md'}\ntargets: [ar]\nretries: 0\n---\n",
    );
    write(
        drop_root.path(),
        "source.md",
        "Visit https://okta.example.com now.\n",
    );
    let drop_provider = Provider::new(|_, _| vec!["تفضل بزيارة https://. الآن.".into()]);
    let dropped = run(drop_root.path(), Some(&drop_provider), &["translate"]);
    assert!(!dropped.status.success());
    assert!(String::from_utf8_lossy(&dropped.stderr).contains("protected tokens"));
    assert!(!drop_root.path().join("ar.md").exists());
}

#[test]
fn url_sentence_and_cjk_punctuation_boundaries_preserve_url_and_placeholder_validation() {
    // Exact entry 41 from Tuist's server/priv/gettext/dashboard_account.pot.
    // Historical rejected Japanese response bodies from run 50180056759 were
    // not retained; these synthetic translations reproduce the URL trailing-period
    // and CJK punctuation-boundary failures alongside strict negative controls.
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/authentication_settings_live.html.heex:788
#, elixir-autogen, elixir-format
msgid "The base URL of your identity provider, for example https://auth.example.com."
msgstr ""
"#;
    for (msgstr, valid) in [
        // Natural Japanese and parenthesized translations around the bare URL.
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com）です。",
            true,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com）。",
            true,
        ),
        (
            "ID プロバイダーのベース URL。例: https://auth.example.com。",
            true,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com など）。",
            true,
        ),
        (
            "「https://auth.example.com」のような ID プロバイダーのベース URL。",
            true,
        ),
        (
            "ID プロバイダーのベース URL (例: https://auth.example.com).",
            true,
        ),
        // Negative controls: changed host/scheme/path/query/fragment, directly
        // attached non-delimiter prose, dropped URL, or duplicated URL.
        (
            "ID プロバイダーのベース URL（例: https://evil.example.com）。",
            false,
        ),
        (
            "ID プロバイダーのベース URL（例: http://auth.example.com）。",
            false,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com/v2）。",
            false,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com?next=1）。",
            false,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.com#frag）。",
            false,
        ),
        (
            "ID プロバイダーのベース URL（例: https://auth.example.comなど）。",
            false,
        ),
        ("ID プロバイダーのベース URL。", false),
        (
            "ID プロバイダーのベース URL（https://auth.example.com、https://auth.example.com）。",
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_account.pot': 'ja.po'}\ntargets: [ja]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard_account.pot", pot);
        let reply = msgstr.to_owned();
        let provider = Provider::new(move |units, _| {
            assert_eq!(units.len(), 1);
            let mut catalog = rspolib::pofile(units[0].as_str()).unwrap();
            catalog.metadata.insert("Language".into(), "ja".into());
            catalog
                .metadata
                .insert("Plural-Forms".into(), "nplurals=1; plural=0;".into());
            catalog.entries[0].msgstr = Some(reply.clone());
            let mut header = catalog.clone();
            header.entries.clear();
            let mut s = header.to_string();
            s.push('\n');
            s.push_str(&catalog.entries[0].to_string_with_wrapwidth(usize::MAX));
            vec![s]
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if valid {
            success(result);
            let output = fs::read_to_string(root.path().join("ja.po")).unwrap();
            let catalog = rspolib::pofile(output.as_str()).unwrap();
            assert_eq!(catalog.entries[0].msgstr.as_deref(), Some(msgstr));
            let calls = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .env("STRUO_CACHE_PROVIDER", "local")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), calls);
        } else {
            assert!(
                !result.status.success(),
                "accepted invalid msgstr: {msgstr}"
            );
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("protected tokens"),
                "stderr for {msgstr}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(!root.path().join("ja.po").exists());
        }
    }

    // Balanced parentheses, Unicode middle-dot URLs, and combined URL + placeholder controls.
    let mixed_pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/auth.ex:10
msgid "Connect %{provider} at https://auth.example.com/oauth?scope=openid."
msgstr ""

#: lib/tuist_web/live/auth.ex:20
msgid "See https://en.wikipedia.org/wiki/Rust_(programming_language) and https://ja.wikipedia.org/wiki/アラン・チューリング."
msgstr ""
"#;
    for (first, second, valid) in [
        (
            "%{provider}（https://auth.example.com/oauth?scope=openid）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language) と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            true,
        ),
        // Changed query parameter.
        (
            "%{provider}（https://auth.example.com/oauth?scope=email）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language) と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            false,
        ),
        // Changed path.
        (
            "%{provider}（https://auth.example.com/login?scope=openid）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language) と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            false,
        ),
        // Dropped placeholder.
        (
            "プロバイダー（https://auth.example.com/oauth?scope=openid）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language) と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            false,
        ),
        // Duplicated placeholder.
        (
            "%{provider} と %{provider}（https://auth.example.com/oauth?scope=openid）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language) と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            false,
        ),
        // Truncated balanced URL parenthesis.
        (
            "%{provider}（https://auth.example.com/oauth?scope=openid）に接続します。",
            "https://en.wikipedia.org/wiki/Rust_(programming_language と https://ja.wikipedia.org/wiki/アラン・チューリング を参照してください。",
            false,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'mixed.pot': 'ja.po'}\ntargets: [ja]\nretries: 0\n---\n",
        );
        write(root.path(), "mixed.pot", mixed_pot);
        let replies = [first.to_owned(), second.to_owned()];
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .enumerate()
                .map(|(idx, unit)| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog.metadata.insert("Language".into(), "ja".into());
                    catalog
                        .metadata
                        .insert("Plural-Forms".into(), "nplurals=1; plural=0;".into());
                    catalog.entries[0].msgstr = Some(replies[idx].clone());
                    let mut header = catalog.clone();
                    header.entries.clear();
                    let mut s = header.to_string();
                    s.push('\n');
                    s.push_str(&catalog.entries[0].to_string_with_wrapwidth(usize::MAX));
                    s
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if valid {
            success(result);
        } else {
            assert!(!result.status.success(), "accepted invalid pair: {first} / {second}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("protected tokens"));
            assert!(!root.path().join("ja.po").exists());
        }
    }

    // Markdown autolink delimiting keeps trailing sentence punctuation outside <...>.
    let md_root = TempDir::new().unwrap();
    write(
        md_root.path(),
        "L10N.md",
        "---\nsources: {'source.md': 'ja.md'}\ntargets: [ja]\nretries: 0\n---\n",
    );
    write(
        md_root.path(),
        "source.md",
        "For example https://auth.example.com.\n",
    );
    let md_provider = Provider::new(|units, _| {
        assert_eq!(units, ["For example <https://auth.example.com>."]);
        vec!["例: <https://auth.example.com>。".into()]
    });
    success(run(md_root.path(), Some(&md_provider), &["translate"]));
    assert_eq!(
        fs::read_to_string(md_root.path().join("ja.md")).unwrap(),
        "例: <https://auth.example.com>。\n"
    );
}

#[test]
fn gettext_headerless_plural_catalog_falls_back_to_locale_cldr_plural_forms() {
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/dashboard_account.ex:463
#, elixir-autogen, elixir-format
msgid "%{count} seat"
msgid_plural "%{count} seats"
msgstr[0] ""
msgstr[1] ""
"#;

    // 1. Brand-new headerless yue_Hant catalog (no existing .po file) where the
    //    model omits Plural-Forms completely or leaves it blank.
    for returned_forms in [None, Some(""), Some("   ")] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_account.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard_account.pot", pot);
        let provider = Provider::new(move |units, _| {
            assert_eq!(units.len(), 1);
            let mut catalog = rspolib::pofile(units[0].as_str()).unwrap();
            catalog.metadata.clear();
            catalog
                .metadata
                .insert("Language".into(), "yue_Hant".into());
            if let Some(forms) = returned_forms {
                catalog
                    .metadata
                    .insert("Plural-Forms".into(), forms.to_owned());
            }
            catalog.entries[0].msgstr_plural = vec!["%{count} 個席位".into()];
            vec![catalog.to_string()]
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let output = fs::read_to_string(root.path().join("yue_Hant.po")).unwrap();
        let catalog = rspolib::pofile(output.as_str()).unwrap();
        assert_eq!(catalog.metadata["Language"], "yue_Hant");
        assert_eq!(catalog.metadata["Plural-Forms"], "nplurals=1; plural=0;");
        assert_eq!(catalog.entries[0].msgstr_plural, vec!["%{count} 個席位"]);
        let calls = provider.count();
        let replay = success(
            Command::new(env!("CARGO_BIN_EXE_l10n"))
                .args(["-C", root.path().to_str().unwrap(), "translate"])
                .env("L10N_API_URL", &provider.url)
                .env_remove("L10N_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .env_remove("GITHUB_OUTPUT")
                .env("STRUO_CACHE_PROVIDER", "local")
                .output()
                .unwrap(),
        );
        assert_eq!(replay["skipped"], 1);
        assert_eq!(provider.count(), calls);
    }

    // 2. Locale fallback across all Tuist-configured locales (plus pt_BR) when
    //    no Plural-Forms exists yet and the model omits it.
    let single = "nplurals=1; plural=0;";
    let dual = "nplurals=2; plural=(n != 1);";
    let dual_gt1 = "nplurals=2; plural=(n > 1);";
    let polish =
        "nplurals=3; plural=(n==1 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);";
    let russian = "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);";
    let arabic = "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);";
    for (locale, expected_forms, count) in [
        ("yue", single, 1),
        ("yue_Hant", single, 1),
        ("zh_Hans", single, 1),
        ("zh_Hant", single, 1),
        ("ja", single, 1),
        ("ko", single, 1),
        ("ka", single, 1),
        ("es", dual, 2),
        ("pt", dual, 2),
        ("pt_BR", dual_gt1, 2),
        ("tr", dual, 2),
        ("pl", polish, 3),
        ("ru", russian, 3),
        ("ar", arabic, 6),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!(
                "---\nsources: {{'dashboard_account.pot': '{locale}.po'}}\ntargets: [{locale}]\nretries: 0\n---\n"
            ),
        );
        write(root.path(), "dashboard_account.pot", pot);
        let loc = locale.to_owned();
        let provider = Provider::new(move |units, _| {
            let mut catalog = rspolib::pofile(units[0].as_str()).unwrap();
            catalog.metadata.clear();
            catalog.metadata.insert("Language".into(), loc.clone());
            // For Arabic, omit %{count} on zero/one/two single-value forms to
            // confirm the fallback expression works with plural_singles too.
            catalog.entries[0].msgstr_plural = (0..count)
                .map(|idx| {
                    if loc == "ar" && idx <= 2 {
                        format!("form-{idx}")
                    } else {
                        format!("%{{count}} form-{idx}")
                    }
                })
                .collect();
            vec![catalog.to_string()]
        });
        success(run(root.path(), Some(&provider), &["translate"]));
        let output = fs::read_to_string(root.path().join(format!("{locale}.po"))).unwrap();
        let catalog = rspolib::pofile(output.as_str()).unwrap();
        assert_eq!(
            catalog.metadata["Plural-Forms"], expected_forms,
            "locale {locale}"
        );
        assert_eq!(catalog.entries[0].msgstr_plural.len(), count);
    }

    // 3. Negative controls on a headerless catalog:
    //    - Unknown locale omitting Plural-Forms still fails.
    //    - Known locale omitting Plural-Forms with wrong form count fails.
    //    - Known locale returning a present-but-wrong Plural-Forms fails.
    for (locale, returned_forms, count, expected_error) in [
        (
            "xx",
            None,
            1,
            "plural catalog requires a Plural-Forms header",
        ),
        ("yue_Hant", None, 2, "gettext plural count mismatch"),
        ("es", None, 1, "gettext plural count mismatch"),
        (
            "yue_Hant",
            Some("broken"),
            1,
            "plural catalog requires a Plural-Forms header",
        ),
        (
            "yue_Hant",
            Some("nplurals=2; plural=(n != 1);"),
            1,
            "gettext plural count mismatch",
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!(
                "---\nsources: {{'dashboard_account.pot': '{locale}.po'}}\ntargets: [{locale}]\nretries: 0\n---\n"
            ),
        );
        write(root.path(), "dashboard_account.pot", pot);
        let loc = locale.to_owned();
        let provider = Provider::new(move |units, _| {
            let mut catalog = rspolib::pofile(units[0].as_str()).unwrap();
            catalog.metadata.clear();
            catalog.metadata.insert("Language".into(), loc.clone());
            if let Some(forms) = returned_forms {
                catalog
                    .metadata
                    .insert("Plural-Forms".into(), forms.to_owned());
            }
            catalog.entries[0].msgstr_plural = (0..count)
                .map(|idx| format!("%{{count}} form-{idx}"))
                .collect();
            vec![catalog.to_string()]
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        assert!(
            !result.status.success(),
            "accepted invalid case locale={locale} forms={returned_forms:?} count={count}"
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains(expected_error),
            "expected {expected_error:?}, got: {stderr}"
        );
        assert!(!root.path().join(format!("{locale}.po")).exists());
    }
}

#[test]
fn gettext_units_keep_the_one_matching_entry_and_report_entry_count_mismatches() {
    // Entries around Tuist dashboard_auth.pot units 262-264 that repeatedly
    // came back with the wrong number of active entries.
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/connect_live.ex:223
#, elixir-autogen, elixir-format
msgid "Setup configures your project, enables dependency caching, and installs compile and test aliases. Commit the updated mix.exs for your team."
msgstr ""

#: lib/tuist_web/components/user_security.ex:191
#, elixir-autogen, elixir-format
msgid "%{name} will no longer connect to your sandboxes. Open sessions stay connected until they end."
msgstr ""

#: lib/tuist_web/live/authentication_settings_live.html.heex:312
#, elixir-autogen, elixir-format
msgid "Add"
msgstr ""
"#;
    let name = "%{name} will no longer connect to your sandboxes. Open sessions stay connected until they end.";
    let translations = [
        "設定會配置你嘅專案、啟用依賴快取，並安裝編譯同測試別名。請為團隊提交更新咗嘅 mix.exs。",
        "%{name} 將唔再連接到你嘅沙盒。已開啟嘅工作階段會保持連線直到結束。",
        "新增",
    ];
    let neighbor = "\n#: lib/tuist_web/live/authentication_settings_live.html.heex:312\nmsgid \"Add\"\nmsgstr \"新增\"\n";
    let unrelated = "\nmsgid \"Add SSH key\"\nmsgstr \"新增 SSH 金鑰\"\n";
    let hash = blake3::hash(name.as_bytes()).to_hex()[..12].to_owned();
    // (mode, accepted, expected diagnostic)
    for (mode, accepted, diagnostic) in [
        ("neighbor", true, ""),
        ("header", true, ""),
        ("neighbor-and-header", true, ""),
        ("unrelated", true, ""),
        ("replaced", false, "expected 1, got 2 (0 matching"),
        ("repeated", false, "expected 1, got 2 (2 matching"),
        ("empty", false, "expected 1, got 0 (0 matching"),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_auth.pot': 'yue_Hant.po'}\ntargets: [yue_Hant]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard_auth.pot", pot);
        write(
            root.path(),
            "yue_Hant.po",
            "msgid \"\"\nmsgstr \"Language: yue_Hant\\nMIME-Version: 1.0\\nContent-Type: text/plain; charset=UTF-8\\nContent-Transfer-Encoding: 8bit\\nPlural-Forms: \\n\"\n",
        );
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    let entry = &mut catalog.entries[0];
                    let position = if entry.msgid == name {
                        1
                    } else if entry.msgid == "Add" {
                        2
                    } else {
                        0
                    };
                    entry.msgstr = Some(translations[position].into());
                    let text = catalog.to_string();
                    if position != 1 {
                        return text;
                    }
                    let header = "msgid \"\"\nmsgstr \"Language: yue_Hant\\n\"\n\n";
                    let mut header_only = catalog.clone();
                    header_only.entries.clear();
                    match mode {
                        "neighbor" => format!("{text}{neighbor}"),
                        "header" => format!("{header}{text}"),
                        "neighbor-and-header" => format!("{header}{text}{neighbor}"),
                        "unrelated" => format!("{text}{unrelated}"),
                        "replaced" => format!("{}{neighbor}{unrelated}", header_only),
                        "repeated" => {
                            let entry = catalog.entries[0].to_string();
                            format!("{text}\n{entry}\n")
                        }
                        "empty" => header_only.to_string(),
                        _ => unreachable!(),
                    }
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        if accepted {
            success(result);
            let output = fs::read_to_string(root.path().join("yue_Hant.po")).unwrap();
            let catalog = rspolib::pofile(output.as_str()).unwrap();
            let values = catalog
                .entries
                .iter()
                .map(|e| (e.msgid.as_str(), e.msgstr.as_deref().unwrap()))
                .collect::<Vec<_>>();
            assert_eq!(values.len(), 3, "{mode}");
            assert_eq!(values[1], (name, translations[1]), "{mode}");
            assert_eq!(values[2], ("Add", translations[2]), "{mode}");
            // Translation memory holds the selected entry: an unchanged
            // credential-free rerun makes no provider calls.
            let calls = provider.count();
            let replay = success(
                Command::new(env!("CARGO_BIN_EXE_l10n"))
                    .args(["-C", root.path().to_str().unwrap(), "translate"])
                    .env("L10N_API_URL", &provider.url)
                    .env_remove("L10N_API_KEY")
                    .env_remove("OPENAI_API_KEY")
                    .env_remove("GITHUB_OUTPUT")
                    .env("STRUO_CACHE_PROVIDER", "local")
                    .output()
                    .unwrap(),
            );
            assert_eq!(replay["skipped"], 1);
            assert_eq!(provider.count(), calls);
        } else {
            assert!(!result.status.success(), "accepted {mode}");
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                stderr.contains("invalid translation unit 2: gettext active entry count changed")
                    && stderr.contains(diagnostic)
                    && stderr.contains(&hash),
                "{mode}: {stderr}"
            );
            for text in translations.iter().chain(["新增 SSH 金鑰"].iter()) {
                assert!(
                    !stderr.contains(text),
                    "{mode} leaked translated text: {stderr}"
                );
            }
            assert!(!fs::read_to_string(root.path().join("yue_Hant.po"))
                .unwrap()
                .contains("沙盒"));
        }
    }
}

#[test]
fn gettext_zero_entry_responses_report_their_shape_without_translated_text() {
    // Units 1, 22, 188 and 200 of Tuist's dashboard_cache.pot came back from
    // the model with no active entry ("expected 1, got 0") on 0.1.43.
    let pot = r#"msgid ""
msgstr ""

#: lib/tuist_web/live/cache_live.ex:10
#, elixir-autogen, elixir-format
msgid "%{duplicates_count} duplicates"
msgstr ""

#: lib/tuist_web/live/cache_live.ex:20
#, elixir-autogen, elixir-format
msgid "Bundle"
msgstr ""

#: lib/tuist_web/live/cache_live.ex:30
#, elixir-autogen, elixir-format
msgid "Reason"
msgstr ""

#: lib/tuist_web/live/cache_live.ex:40
#, elixir-autogen, elixir-format
msgid "The module's own reported inputs stayed the same, but a dependency or external package hash changed."
msgstr ""
"#;
    let header =
        "msgid \"\"\nmsgstr \"Language: zh_Hans\\nPlural-Forms: nplurals=1; plural=0;\\n\"\n";
    // (response for "Reason", expected shape; None means accepted)
    let obsolete = format!("{header}\n#~ msgid \"Reason\"\n#~ msgstr \"原因\"\n");
    for (reply, shape) in [
        (
            format!("{header}\n#: lib/tuist_web/live/cache_live.ex:30\n#, elixir-autogen, elixir-format\nmsgid \"Reason\"\nmsgstr \"原因\"\n"),
            None,
        ),
        (
            header.to_owned(),
            Some(format!("response shape: {} bytes, 2 header fields, 0 obsolete entries, 1 msgid lines, 1 msgstr lines, 0 comment lines", header.len())),
        ),
        (
            obsolete.clone(),
            Some(format!("response shape: {} bytes, 2 header fields, 1 obsolete entries, 1 msgid lines, 1 msgstr lines, 2 comment lines", obsolete.len())),
        ),
        (
            "msgid \"\"\nmsgstr \"原因\"\n".to_owned(),
            Some("0 header fields, 0 obsolete entries, 1 msgid lines, 1 msgstr lines, 0 comment lines".to_owned()),
        ),
        (
            String::new(),
            Some("response shape: 0 bytes, 0 header fields, 0 obsolete entries, 0 msgid lines".to_owned()),
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_cache.pot': 'zh_Hans.po'}\ntargets: [zh_Hans]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard_cache.pot", pot);
        let bad = reply.clone();
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    if catalog.entries[0].msgid == "Reason" {
                        return bad.clone();
                    }
                    catalog.metadata.insert("Language".into(), "zh_Hans".into());
                    let entry = &mut catalog.entries[0];
                    entry.msgstr = Some(format!("译 {}", entry.msgid));
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let stderr = String::from_utf8_lossy(&result.stderr);
        match shape {
            None => {
                success(result);
            }
            Some(shape) => {
                assert!(!result.status.success(), "accepted {reply:?}");
                assert!(
                    stderr.contains("invalid translation unit 3: gettext active entry count changed: expected 1, got 0 (0 matching")
                        && stderr.contains(&shape),
                    "{reply:?}: {stderr}"
                );
                assert!(!stderr.contains("原因"), "leaked translated text: {stderr}");
                assert!(!root.path().join("zh_Hans.po").exists());
            }
        }
    }
    // Tuist's ru, pt and pl dashboard_tests.po replies at 06fb655 were exactly the
    // unit's header. The retry names the dropped msgid; the log keeps the hash.
    let root = TempDir::new().unwrap();
    write(
        root.path(),
        "L10N.md",
        "---\nsources: {'dashboard_cache.pot': 'zh_Hans.po'}\ntargets: [zh_Hans]\nretries: 1\n---\n",
    );
    write(root.path(), "dashboard_cache.pot", pot);
    let provider = Provider::new(move |units, call| {
        units
            .iter()
            .map(|unit| {
                let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                if call == 0 && catalog.entries[0].msgid == "Reason" {
                    return header.to_owned();
                }
                catalog.metadata.insert("Language".into(), "zh_Hans".into());
                let entry = &mut catalog.entries[0];
                entry.msgstr = Some(format!("译 {}", entry.msgid));
                catalog.to_string()
            })
            .collect()
    });
    let result = run(root.path(), Some(&provider), &["translate"]);
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    success(result);
    let requests = provider.requests.lock().unwrap();
    let feedback = requests[1]["messages"][2]["content"].as_str().unwrap();
    assert!(
        feedback.contains("invalid translation unit 3: the reply for the input with msgid \"Reason\" had only the catalog header and no message entry"),
        "{feedback}"
    );
    assert!(!feedback.contains("response shape"), "{feedback}");
    let retry = stderr.lines().find(|l| l.starts_with("Retrying")).unwrap();
    assert!(
        retry.contains("expected 1, got 0") && retry.contains("response shape: "),
        "{retry}"
    );
    assert!(!retry.contains("Reason"), "{retry}");
}

#[test]
fn token_mismatch_feedback_names_tokens_and_logs_name_source_tokens_only() {
    // Unit 40 of Tuist's test-code-coverage/elixir.md (also unit 29 of
    // generated-xcode-project.md). Its yue_Hant and ja translations kept
    // failing with "0 missing, 1 unexpected protected tokens".
    let sentence = "By default, a job is skipped when one it depends on failed or was skipped. `!cancelled()` runs it anyway: failed tests still reported their coverage. Prefer it to `always()`, which also completes the commit of a cancelled workflow before all of its tests ran. On other CI providers, set the job to run whatever the result of the test jobs.";
    // (rewrite of the first attempt, retries, expected detail, text that must not leak)
    for (mutation, retries, detail, private) in [
        // Replacing the pronoun with the code span repeats a source token.
        (
            "Prefer `!cancelled()` to",
            1,
            "repeated more often than in the source: \"`!cancelled()`\" (source 1, translation 2)",
            None,
        ),
        // An invented token is named only to the model that wrote it.
        (
            "Prefer it to `always()` or `failure()`",
            1,
            "(0 missing, 1 unexpected protected tokens); 1 not present in the source: remove them",
            Some("failure()"),
        ),
        (
            "Prefer it to `always()` or `failure()`",
            0,
            "(0 missing, 1 unexpected protected tokens); 1 not present in the source: remove them",
            Some("failure()"),
        ),
        (
            "Prefer it to always()",
            0,
            "(1 missing, 0 unexpected protected tokens); missing: \"`always()`\" (source 1, translation 0)",
            None,
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'en.md': 'yue_Hant.md'}}\ntargets: [yue_Hant]\nretries: {retries}\n---\n"),
        );
        write(root.path(), "en.md", &format!("{sentence}\n"));
        let provider = Provider::new(move |units, index| {
            units
                .iter()
                .map(|unit| {
                    if index == 0 {
                        unit.replace("Prefer it to `always()`", mutation)
                    } else {
                        // The repair request shields code as markers; keep them once.
                        unit.clone()
                    }
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        if retries > 0 {
            success(result);
            let requests = provider.requests.lock().unwrap();
            let feedback = requests[1]["messages"][2]["content"].as_str().unwrap();
            assert!(stderr.contains(detail), "{stderr}");
            if let Some(private) = private {
                assert!(
                    feedback.contains(&format!("1 not present in the source: \"`{private}`\" (translation 1); remove them")),
                    "{feedback}"
                );
                assert!(!stderr.contains(private), "{stderr}");
            } else {
                assert!(feedback.contains(detail), "{feedback}");
            }
            assert_eq!(
                fs::read_to_string(root.path().join("yue_Hant.md")).unwrap(),
                format!("{sentence}\n")
            );
        } else {
            assert!(!result.status.success(), "accepted {mutation}");
            assert!(
                stderr.contains(&format!("invalid translation unit 1: translation changed placeholders, code, or URLs {detail}")),
                "{stderr}"
            );
            if let Some(private) = private {
                assert!(!stderr.contains(private), "{stderr}");
            }
            assert!(!root.path().join("yue_Hant.md").exists());
        }
    }
}

#[test]
fn gettext_units_restore_retyped_source_spaces_and_name_plural_forms_in_feedback() {
    // Exact Tuist dashboard_sandboxes.pot entry 282 and dashboard_runners.pot
    // entry 315 at 381620e, with Tuist's ar and tr headers. ar/es retyped the
    // no-break space in the msgid; tr kept dropping %{count} from msgstr[0].
    let nbsp = "#, elixir-autogen, elixir-format\nmsgid \"Booting the simulator… %{seconds}\u{a0}s\"\nmsgstr \"\"\n";
    let plural = "#, elixir-autogen, elixir-format\nmsgid \"The runner's machine ran out of memory, and the system stopped a process to free it.\"\nmsgid_plural \"The runner's machine ran out of memory, and the system stopped %{count} processes to free it.\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n";
    let vcpu = "#, elixir-autogen, elixir-format\nmsgid \"%{memory} GB · %{count} guaranteed vCPU\"\nmsgid_plural \"%{memory} GB · %{count} guaranteed vCPUs\"\nmsgstr[0] \"\"\nmsgstr[1] \"\"\n";
    let turkish = "nplurals=2; plural=(n>1);";
    let georgian = "nplurals=1; plural=0;";
    let vcpus = "%{memory} GB · %{count} გარანტირებული vCPU";
    // (pot, Plural-Forms, msgid rewrite, first msgstrs, retried msgstrs, error or feedback detail)
    let one = "Çalıştırıcının belleği doldu ve sistem bir işlemi durdurdu.";
    let counted = "Çalıştırıcının belleği doldu ve sistem %{count} işlemi durdurdu.";
    for (pot, forms, rewrite, first, retried, detail) in [
        // A plain space for the no-break space is the same source key.
        (nbsp, turkish, Some(("\u{a0}", " ")), vec!["Simülatör başlatılıyor… %{seconds} sn"], None, None),
        // Words, not whitespace: still a changed msgid.
        (nbsp, turkish, Some(("Booting", "Starting")), vec!["Simülatör başlatılıyor… %{seconds} sn"], None, Some("field msgid changed")),
        // Restored keys never excuse a changed translation.
        (nbsp, turkish, Some(("\u{a0}", " ")), vec!["Simülatör başlatılıyor…"], None, Some("protected tokens")),
        // Form 0 shows n = 0 and 1 under plural=(n>1); the retry says so.
        (plural, turkish, None, vec![one, counted], Some(vec![counted, counted]), Some("msgstr[0] is shown for several counts (n = 0, 1), so it follows msgid_plural and keeps all its tokens")),
        (plural, turkish, None, vec![one, counted], None, Some("msgstr[0] is shown for several counts (n = 0, 1)")),
        // dashboard_sandboxes.pot entry 256 under ka's one-form header.
        (vcpu, georgian, None, vec![vcpus, vcpus], Some(vec![vcpus]), Some("Plural-Forms requires 1 msgstr[] forms, got 2; this language has one plural form: write only msgstr[0]")),
    ] {
        let root = TempDir::new().unwrap();
        let retries = usize::from(retried.is_some());
        write(
            root.path(),
            "L10N.md",
            &format!("---\nsources: {{'dashboard.pot': 'tr.po'}}\ntargets: [tr]\nretries: {retries}\n---\n"),
        );
        write(root.path(), "dashboard.pot", &format!("msgid \"\"\nmsgstr \"\"\n\n{pot}"));
        let existing = format!("msgid \"\"\nmsgstr \"Language: tr\\nPlural-Forms: {forms}\\n\"\n");
        write(root.path(), "tr.po", &existing);
        let attempts = [first.clone(), retried.clone().unwrap_or_default()];
        let provider = Provider::new(move |units, call| {
            units
                .iter()
                .map(|unit| {
                    let unit = match rewrite {
                        Some((from, to)) => unit.replace(from, to),
                        None => unit.clone(),
                    };
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    let entry = &mut catalog.entries[0];
                    let msgstrs = &attempts[call.min(1)];
                    if entry.msgid_plural.is_some() {
                        entry.msgstr_plural = msgstrs.iter().map(|s| s.to_string()).collect();
                    } else {
                        entry.msgstr = Some(msgstrs[0].to_owned());
                    }
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        let output = fs::read_to_string(root.path().join("tr.po")).unwrap();
        match (retried.is_some(), detail) {
            (false, None) => {
                success(result);
                let entry = rspolib::pofile(output.as_str()).unwrap().entries[0].clone();
                assert_eq!(entry.msgid, "Booting the simulator… %{seconds}\u{a0}s");
                assert_eq!(entry.msgstr.unwrap(), first[0]);
            }
            (true, Some(detail)) => {
                success(result);
                let requests = provider.requests.lock().unwrap();
                let feedback = requests[1]["messages"][2]["content"].as_str().unwrap();
                assert!(feedback.contains(detail), "{feedback}");
                let entry = rspolib::pofile(output.as_str()).unwrap().entries[0].clone();
                assert_eq!(entry.msgstr_plural, retried.clone().unwrap());
            }
            (false, Some(detail)) => {
                assert!(!result.status.success(), "accepted {first:?}");
                assert!(stderr.contains(detail), "{stderr}");
                assert_eq!(output, existing);
            }
            (true, None) => unreachable!(),
        }
    }
}

#[test]
fn gettext_units_restore_source_references_and_comments() {
    // Exact Tuist dashboard_tests.pot entry 118 at 06fb655. ar, es and pl
    // returned its 19 `#:` references changed; the writer never takes them from a reply.
    let paths = [
        "components/runs/selective_testing_tab.ex:118",
        "live/coverage/components.ex:41",
        "live/coverage_detail_live.html.heex:300",
        "live/coverage_detail_live.html.heex:427",
        "live/coverage_detail_live.html.heex:513",
        "live/coverage_detail_live.html.heex:638",
        "live/coverage_file_live.html.heex:108",
        "live/flaky_tests_live.html.heex:347",
        "live/once_runs_live.ex:823",
        "live/quarantined_tests_live.html.heex:263",
        "live/shards_live.html.heex:531",
        "live/test_case_live.html.heex:944",
        "live/test_cases_live.html.heex:500",
        "live/test_run_live.html.heex:1216",
        "live/test_run_live.html.heex:1411",
        "live/test_run_live.html.heex:1613",
        "live/test_runs_live.html.heex:443",
        "live/test_selection/run_tab.ex:452",
        "live/tests_live.html.heex:12",
    ];
    let references = paths
        .iter()
        .map(|path| format!("#: lib/tuist_web/{path}\n"))
        .collect::<String>();
    let pot = format!(
        "msgid \"\"\nmsgstr \"\"\n\n{references}#, elixir-autogen, elixir-format\nmsgid \"Search...\"\nmsgstr \"\"\n"
    );
    let source = rspolib::pofile(pot.as_str()).unwrap().entries[0].clone();
    assert_eq!(source.occurrences.len(), 19);
    // (reply rewrite, error) where None means the source references are written.
    for (case, error) in [
        ("drop", None),
        ("reorder", None),
        ("retype", None),
        ("comments", None),
        ("msgid", Some("gettext entry 1 field msgid changed")),
        ("msgctxt", Some("gettext entry 1 field msgctxt changed")),
        ("fuzzy", Some("gettext translation is fuzzy")),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard.pot': 'ar.po'}\ntargets: [ar]\nretries: 0\n---\n",
        );
        write(root.path(), "dashboard.pot", &pot);
        let provider = Provider::new(move |units, _| {
            units
                .iter()
                .map(|unit| {
                    let mut catalog = rspolib::pofile(unit.as_str()).unwrap();
                    catalog.metadata.insert("Language".into(), "ar".into());
                    let entry = &mut catalog.entries[0];
                    entry.msgstr = Some("بحث...".into());
                    // Every metadata rewrite also drops references, as models did.
                    entry.occurrences.truncate(14);
                    match case {
                        "reorder" => entry.occurrences.reverse(),
                        "retype" => {
                            entry.occurrences[3] =
                                ("lib/tuist_web/live/coverage_detail.heex".into(), "".into())
                        }
                        "comments" => {
                            entry.comment = Some("extracted".into());
                            entry.tcomment = Some("translator".into());
                        }
                        "msgid" => entry.msgid = "Search…".into(),
                        "msgctxt" => entry.msgctxt = Some("tests".into()),
                        "fuzzy" => entry.flags.push("fuzzy".into()),
                        _ => {}
                    }
                    catalog.to_string()
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        match error {
            None => {
                success(result);
                let written = fs::read_to_string(root.path().join("ar.po")).unwrap();
                let entry = rspolib::pofile(written.as_str()).unwrap().entries[0].clone();
                assert_eq!(entry.occurrences, source.occurrences, "{case}");
                assert_eq!(entry.comment, source.comment, "{case}");
                assert_eq!(entry.tcomment, source.tcomment, "{case}");
                assert_eq!(entry.msgstr.as_deref(), Some("بحث..."));
            }
            Some(error) => {
                assert!(!result.status.success(), "accepted {case}");
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(stderr.contains(error), "{case}: {stderr}");
                assert!(!root.path().join("ar.po").exists());
            }
        }
    }
}

#[test]
fn gettext_non_po_replies_name_how_they_start_without_their_text() {
    // Tuist's dashboard_tests.po replies at 06fb655 and 2abdcdf failed with
    // "Syntax error found at line 1 (index 0)" (pl 118, tr 271, yue_Hant 514,
    // ko 569, pt 45, ru 99), and yue_Hant unit 1 came back as 0 bytes.
    let pot = "msgid \"\"\nmsgstr \"\"\n\n#: lib/tuist_web/live/test_run_live.html.heex:456\n#, elixir-autogen, elixir-format\nmsgid \"%{duration}s\"\nmsgstr \"\"\n";
    let catalog = "msgid \"\"\nmsgstr \"Language: tr\\n\"\n\n#: lib/tuist_web/live/test_run_live.html.heex:456\n#, elixir-autogen, elixir-format\nmsgid \"%{duration}s\"\nmsgstr \"%{duration} sn-private\"\n";
    // (first reply, log detail, retry feedback detail); a retry returns `catalog`.
    for (reply, log, feedback) in [
        (
            format!("```po\n{catalog}```\n"),
            "Syntax error found at line 1 (index 0); the reply starts with a Markdown code fence",
            "was not PO text: it starts with a Markdown code fence; return the catalog itself",
        ),
        (
            format!("{{\"po\": {catalog:?}}}"),
            "the reply starts with JSON",
            "it starts with JSON",
        ),
        (
            format!("Here is the sn-private catalog:\n{catalog}"),
            "the reply starts with prose or a label",
            "it starts with prose or a label",
        ),
        (
            format!("<po>\n{catalog}</po>\n"),
            "the reply starts with an XML or HTML tag",
            "it starts with an XML or HTML tag",
        ),
        (
            String::new(),
            "expected 1, got 0",
            "was an empty string; return that input's complete catalog",
        ),
        // A PO keyword with no value is a syntax error, but no other format.
        (
            "msgid\n".to_owned(),
            "Syntax error found at line 1 (index 0)",
            "invalid translated PO catalog",
        ),
    ] {
        let root = TempDir::new().unwrap();
        write(
            root.path(),
            "L10N.md",
            "---\nsources: {'dashboard_tests.pot': 'tr.po'}\ntargets: [tr]\nretries: 1\n---\n",
        );
        write(root.path(), "dashboard_tests.pot", pot);
        let first = reply.clone();
        let provider = Provider::new(move |units, call| {
            units
                .iter()
                .map(|_| {
                    if call == 0 {
                        first.clone()
                    } else {
                        catalog.to_owned()
                    }
                })
                .collect()
        });
        let result = run(root.path(), Some(&provider), &["translate"]);
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        success(result);
        let requests = provider.requests.lock().unwrap();
        let sent = requests[1]["messages"][2]["content"].as_str().unwrap();
        assert!(sent.contains("invalid translation unit 1: "), "{sent}");
        assert!(sent.contains(feedback), "{reply:?}: {sent}");
        if !reply.starts_with("msgid") {
            assert!(
                sent.contains("the reply for the input with msgid \"%{duration}s\""),
                "{sent}"
            );
        }
        let retry = stderr.lines().find(|l| l.starts_with("Retrying")).unwrap();
        assert!(retry.contains(log), "{reply:?}: {retry}");
        assert!(
            !retry.contains("private") && !retry.contains("%{duration}"),
            "{retry}"
        );
        if reply.starts_with("msgid") {
            assert!(!retry.contains("the reply starts with"), "{retry}");
        }
        let written = fs::read_to_string(root.path().join("tr.po")).unwrap();
        assert!(
            written.contains("msgstr \"%{duration} sn-private\""),
            "{written}"
        );
    }
}
