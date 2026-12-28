"""Exercise pending-PR recovery with real Git remotes and the built l10n CLI."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import base64
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import textwrap
import threading
import time
import unittest


REPO = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("L10N_BINARY", REPO / ".struo/out/l10n/l10n")).resolve()
CHECKPOINT = [str(BINARY), "checkpoint", "publish"]


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.calls = []
        calls = self.calls
        self.blocked = threading.Event()
        self.release = threading.Event()
        self.addCleanup(self.release.set)
        blocked, release = self.blocked, self.release

        class Provider(BaseHTTPRequestHandler):
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                units = json.loads(request["messages"][1]["content"])
                calls.append(units)
                if "Wait for cancellation" in units:
                    blocked.set()
                    release.wait(30)
                output = [s.replace("Hello", "Hallo").replace("Welcome", "Willkommen") for s in units]
                body = json.dumps({"choices": [{"finish_reason": "stop", "message": {
                    "content": json.dumps(output),
                }}]}).encode()
                self.send_response(200)
                self.end_headers()
                try:
                    self.wfile.write(body)
                except BrokenPipeError:
                    pass

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "l10n").symlink_to(BINARY)
        gh = tools / "gh"
        gh.write_text('#!/bin/sh\ncat "$PR_FIXTURE"\n')
        gh.chmod(0o755)
        self.fixture = self.root / "pr.json"
        self.env = {
            **os.environ, "PATH": f"{tools}:{os.environ['PATH']}",
            "PR_FIXTURE": str(self.fixture), "GITHUB_REPOSITORY": "fixture/repository",
            "L10N_BRANCH": "l10n/translations", "STRUO_CACHE_PROVIDER": "local",
            "L10N_API_URL": f"http://127.0.0.1:{server.server_port}",
        }
        for key in ("L10N_API_KEY", "OPENAI_API_KEY", "GITHUB_OUTPUT"):
            self.env.pop(key, None)
        self.remote = self.root / "origin.git"
        self.work = self.root / "work"
        self.command(self.root, "git", "init", "--quiet", "--bare", str(self.remote))
        self.command(self.root, "git", "init", "--quiet", "-b", "main", str(self.work))
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.write(".gitignore", ".l10n/\n")
        self.write("L10N.md", "---\nsources: {'source.txt': 'de.txt'}\ntargets: [de]\n---\n")
        self.source = "Hello\nline two\nline three\nline four\nline five\nOriginal end\n"
        self.write("source.txt", self.source)
        self.write("de.txt", self.source.replace("Hello", "Before"))
        self.git("add", ".")
        self.commit("initial sources")
        self.git("remote", "add", "origin", self.remote.as_uri())
        self.git("push", "--quiet", "origin", "main")
        self.git("switch", "--quiet", "-c", "l10n/translations")
        self.translate(self.work, credentials=True)
        self.lock = (self.work / ".10n/source.txt/de.lock").read_bytes()
        self.git("add", "de.txt", ".10n")
        self.commit("pending translations")
        self.publish_pending()
        self.git("switch", "--quiet", "main")

    def command(self, cwd, *args, check=True, env=None):
        result = subprocess.run(args, cwd=cwd, env=env or self.env,
                                text=True, capture_output=True)
        if check:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def git(self, *args):
        return self.command(self.work, "git", *args).stdout.strip()

    def write(self, path, contents):
        target = self.work / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(contents)

    def commit(self, message):
        self.git("-c", "core.hooksPath=/dev/null", "commit", "--quiet", "-m", message)

    def publish_pending(self):
        self.git("push", "--quiet", "origin", "l10n/translations")
        self.fixture.write_text(json.dumps([{
            "headRefOid": self.git("rev-parse", "l10n/translations"),
            "isCrossRepository": False,
        }]))

    def fresh_checkout(self):
        checkout = self.root / "fresh"
        self.command(self.root, "git", "clone", "--quiet", "--depth=1", "--branch", "main",
                     self.remote.as_uri(), str(checkout))
        return checkout

    def recover(self, checkout, check=True):
        return self.command(checkout, "l10n", "recover", check=check)

    def translate(self, checkout, credentials=False, check=True):
        env = dict(self.env)
        if credentials:
            env["L10N_API_KEY"] = "fixture-not-a-secret"
        return self.command(checkout, "l10n", "translate", env=env, check=check)

    def action_step(self, name):
        steps = (REPO / "action.yml").read_text().split("    - name: ")
        step = next(step for step in steps if step.startswith(name + "\n"))
        return textwrap.dedent(step.split("      run: |\n", 1)[1])

    def test_fresh_rerun_reuses_pending_locks_without_credentials(self):
        checkout = self.fresh_checkout()
        before = self.translate(checkout, check=False)
        self.assertNotEqual(before.returncode, 0)
        self.assertIn("set L10N_API_KEY", before.stderr)
        self.recover(checkout)
        after = json.loads(self.translate(checkout).stdout)
        self.assertEqual(after["changed"], [])
        self.assertEqual(after["skipped"], 1)
        self.assertEqual(len(self.calls), 1)
        self.assertEqual((checkout / ".10n/source.txt/de.lock").read_bytes(), self.lock)
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Hallo"))
        paths = json.loads((checkout / ".l10n/pending.json").read_text())["paths"]
        self.assertEqual(set(paths), {"de.txt", ".10n/source.txt/de.lock"})
        staged = self.command(checkout, "git", "diff", "--cached", "--name-only").stdout.splitlines()
        self.assertEqual(staged, [])
        self.command(checkout, "git", "add", "--all", "--", *paths)
        tree = self.command(checkout, "git", "write-tree").stdout.strip()
        self.assertEqual(tree, self.git("rev-parse", "l10n/translations^{tree}"))

    def test_new_main_changes_survive_and_conflicts_leave_checkout_untouched(self):
        for conflict in (False, True):
            with self.subTest(conflict=conflict):
                main_output = self.source.replace("Hello", "Main edit") if conflict else self.source.replace("Original end", "Main end").replace("Hello", "Before")
                self.write("de.txt", main_output)
                self.write("unrelated.txt", "newer main content\n")
                self.git("add", "de.txt", "unrelated.txt")
                self.commit("advance main")
                self.git("push", "--quiet", "origin", "main")
                checkout = self.fresh_checkout()
                result = self.recover(checkout, check=False)
                if conflict:
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual((checkout / "de.txt").read_text(), main_output)
                    self.assertFalse((checkout / ".10n").exists())
                    self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.translate(checkout)
                    self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Hallo").replace("Original end", "Main end"))
                self.assertEqual((checkout / "unrelated.txt").read_text(), "newer main content\n")
                shutil.rmtree(checkout)

    def test_pending_manual_edits_survive_and_block_stale_translation(self):
        self.git("switch", "--quiet", "l10n/translations")
        self.write("de.txt", "Human correction\n")
        self.git("add", "de.txt")
        self.commit("review translation")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        checkout = self.fresh_checkout()
        self.recover(checkout)
        self.translate(checkout)
        self.assertEqual((checkout / "de.txt").read_text(), "Human correction\n")
        (checkout / "source.txt").write_text(self.source.replace("Hello", "Welcome"))
        rejected = self.translate(checkout, credentials=True, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("manual changes and stale inputs", rejected.stderr)
        self.assertEqual(len(self.calls), 1)

    def test_changed_sources_on_main_translate_after_recovery(self):
        self.write("source.txt", self.source.replace("Hello", "Welcome"))
        self.git("add", "source.txt")
        self.commit("update source")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        self.recover(checkout)
        summary = json.loads(self.translate(checkout, credentials=True).stdout)
        # Fresh runners have no unit cache; this plain-text fixture has six lines.
        self.assertEqual(summary["translated_units"], 6)
        self.assertEqual(len(self.calls), 2)
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Willkommen"))
        self.assertEqual((checkout / "source.txt").read_text(), self.source.replace("Hello", "Welcome"))

    def test_fresh_runner_reuses_restored_pieces_after_source_changes(self):
        self.write("source.txt", self.source.replace("Hello", "Welcome"))
        self.git("add", "source.txt")
        self.commit("update one source unit")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        # GitHub's cache restores only translation memory, not outputs or locks.
        shutil.copytree(self.work / ".l10n/cache", checkout / ".l10n/cache")
        self.recover(checkout)
        summary = json.loads(self.translate(checkout, credentials=True).stdout)
        self.assertEqual(summary["translated_units"], 1)
        self.assertEqual(summary["cached_units"], 5)
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(self.calls[-1], ["Welcome"])
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Willkommen"))

    def test_failed_run_memory_reuses_completed_sources_on_fresh_retry(self):
        self.write("source.txt", self.source.replace("Hello", "Welcome"))
        self.write("z/source.txt", "Hello again\n")
        self.write("z/L10N.md", "---\nvalidation: ['false']\nretries: 0\n---\n")
        self.write("L10N.md", "---\nsources: {'source.txt': 'de.txt', 'z/source.txt': 'z/de.txt'}\ntargets: [de]\n---\n")
        self.git("add", ".")
        self.commit("add source with failing validator")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        self.recover(checkout)
        failure = self.translate(checkout, credentials=True, check=False)
        self.assertNotEqual(failure.returncode, 0)
        self.assertIn("repository validation command rejected z/de.txt", failure.stderr)
        saved = self.root / "saved-memory"
        shutil.copytree(checkout / ".l10n/cache", saved)
        shutil.rmtree(checkout)
        self.write("z/L10N.md", "---\nvalidation: ['true']\nretries: 0\n---\n")
        self.git("add", "z/L10N.md")
        self.commit("fix validator")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        shutil.copytree(saved, checkout / ".l10n/cache")
        self.recover(checkout)
        summary = json.loads(self.translate(checkout, credentials=True).stdout)
        self.assertEqual(summary["translated_units"], 1)
        self.assertEqual(summary["cached_units"], 6)
        self.assertEqual(self.calls[-1], ["Hello again"])
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Willkommen"))
        self.assertEqual((checkout / "z/de.txt").read_text(), "Hallo again\n")

    def test_parallel_validation_and_checkpoints_survive_another_file_failure(self):
        self.write("L10N.md", "---\nsources: {'input/*.json': 'output/{relpath}'}\ntargets: [de]\nvalidation: [python3, validate.py]\nretries: 0\n---\n")
        self.write("validate.py",
                   "import json, os, pathlib, time\n"
                   "guard = pathlib.Path('.l10n-serialized')\nguard.mkdir()\n"
                   "try:\n"
                   "    time.sleep(0.05)\n"
                   "    text = json.loads(pathlib.Path(os.environ['L10N_OUTPUT']).read_text())[0]\n"
                   "    assert text.startswith('Hallo ') and 'REJECT' not in text\n"
                   "finally:\n    guard.rmdir()\n")
        program = self.root / "checkpoint"
        program.write_text(
            "#!/usr/bin/env python3\nimport pathlib, subprocess, sys\n"
            "guard = pathlib.Path('.l10n-serialized')\nguard.mkdir()\n"
            "try:\n"
            f"    subprocess.run({CHECKPOINT!r}, check=True)\n"
            "finally:\n    guard.rmdir()\n")
        program.chmod(0o755)
        for index in range(6):
            self.write(f"input/{index}.json", json.dumps([f"Hello {index}"]))
        self.git("add", ".")
        self.commit("add parallel validation fixtures")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret")
        args = ("l10n", "translate", "--jobs", "3", "--checkpoint", str(program))
        result = json.loads(self.command(checkout, *args, env=env).stdout)
        self.assertEqual(result["translated_units"], 6)
        paths = result["changed"]
        self.assertEqual(len(paths), 12)
        originals = {path: (checkout / path).read_bytes() for path in paths}
        for index in range(6):
            self.assertEqual(json.loads((checkout / f"output/{index}.json").read_text()), [f"Hallo {index}"])
        records = self.command(checkout, "git", "ls-tree", "-r", "--name-only", "refs/l10n/checkpoints").stdout.splitlines()
        self.assertEqual(len(records), 6)
        (checkout / "input/0.json").write_text('["Hello REJECT"]')
        (checkout / "input/1.json").write_text('["Hello fresh"]')
        failure = self.command(checkout, "l10n", "translate", "--jobs", "2", "--checkpoint", str(program), env=env, check=False)
        self.assertNotEqual(failure.returncode, 0)
        self.assertIn("repository validation command rejected output/0.json", failure.stderr)
        self.assertEqual({path: (checkout / path).read_bytes() for path in paths}, originals)
        records = self.command(checkout, "git", "ls-tree", "-r", "--name-only", "refs/l10n/checkpoints").stdout.splitlines()
        self.assertEqual(len(records), 7)  # Only the other, validated in-flight file was added.
        self.assertEqual(len(list((checkout / ".l10n/cache").glob("*.json"))), 7)
        (checkout / "input/0.json").write_text('["Hello 0"]')
        before = len(self.calls)
        replay = json.loads(self.command(checkout, *args).stdout)
        self.assertEqual(replay["translated_units"], 0)
        self.assertEqual(replay["cached_units"], 1)
        self.assertEqual(replay["skipped"], 5)
        self.assertEqual(len(self.calls), before)
        self.assertEqual(json.loads((checkout / "output/1.json").read_text()), ["Hallo fresh"])

    def test_cancelled_run_durably_checkpoints_completed_files(self):
        self.write("a/source.txt", "Wait for cancellation")
        self.write("L10N.md", "---\nsources: {'a/source.txt': 'a/de.txt', 'source.txt': 'de.txt'}\ntargets: [de]\n---\n")
        self.git("add", ".")
        self.commit("add cancellation fixture")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        (checkout / "unrelated.txt").write_text("do not publish")
        self.command(checkout, "git", "add", "unrelated.txt")
        original_index = self.command(checkout, "git", "write-tree").stdout
        # Simulate the runtime model injected by a workflow, not committed config.
        with (checkout / "L10N.md").open("a") as file:
            file.write("\nRuntime guidance only\n")
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret")
        process = subprocess.Popen(["l10n", "translate", "--jobs", "2", "--checkpoint-branch", "l10n/translations"],
                                   cwd=checkout, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.assertTrue(self.blocked.wait(15), "first source never started")
            # The second file must be durable while the first is still blocked.
            deadline = time.monotonic() + 15
            while not self.command(checkout, "git", "ls-remote", "origin", "refs/heads/l10n/translations-checkpoints").stdout:
                self.assertLess(time.monotonic(), deadline, "completed file was not checkpointed independently")
                time.sleep(0.02)
            process.terminate()
            process.communicate(timeout=10)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
            self.release.set()
        self.assertEqual(self.command(checkout, "git", "write-tree").stdout, original_index)
        self.command(checkout, "git", "fetch", "origin",
                     "refs/heads/l10n/translations-checkpoints:refs/l10n/checkpoints")
        records = self.command(checkout, "git", "ls-tree", "-r", "--name-only", "refs/l10n/checkpoints").stdout.splitlines()
        self.assertEqual(len(records), 1)
        self.assertTrue(records[0].startswith("records/"))
        data = self.command(checkout, "git", "show", f"refs/l10n/checkpoints:{records[0]}").stdout
        record = json.loads(data)
        self.assertEqual(record["output"], self.source.replace("Hello", "Hallo"))
        self.assertEqual(record["lock"]["output_hash"], hashlib.sha256(record["output"].encode()).hexdigest())
        metadata = self.command(checkout, "git", "log", "-1", "--format=%an <%ae>%n%cn <%ce>%n%B", "refs/l10n/checkpoints").stdout
        self.assertEqual(metadata, "l10n[bot] <l10n@users.noreply.github.com>\nl10n[bot] <l10n@users.noreply.github.com>\nchore(l10n): checkpoint validated translations\n\n")
        shutil.rmtree(checkout)
        checkout = self.fresh_checkout()
        # No Actions cache or open PR, and no provider credential. Keep exactly
        # the completed source and its original runtime guidance for this replay.
        config = (checkout / "L10N.md").read_text().replace("'a/source.txt': 'a/de.txt', ", "")
        (checkout / "L10N.md").write_text(config + "\nRuntime guidance only\n")
        self.command(checkout, "l10n", "checkpoint", "restore")
        before = len(self.calls)
        result = json.loads(self.translate(checkout).stdout)
        self.assertEqual(result["translated_units"], 0)
        self.assertEqual(result["cached_units"], 6)
        self.assertEqual(len(self.calls), before)
        self.assertEqual((checkout / "de.txt").read_text(), record["output"])
        # Restoration is memory only: normal manual-edit protection still applies.
        (checkout / "de.txt").write_text("Human edit\n")
        (checkout / "source.txt").write_text("Changed source\n")
        rejected = self.translate(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("manual changes and stale inputs", rejected.stderr)
        self.assertEqual((checkout / "de.txt").read_text(), "Human edit\n")

    def test_action_cancellation_stops_active_writers_before_cache_archive(self):
        source = [f"Hello {index}" for index in range(1000)]
        translated_source = [s.replace("Hello", "Hallo") for s in source]
        unfinished = [f"Welcome {index}" for index in range(40)] + ["Wait for cancellation"]
        self.write("source.json", json.dumps(source))
        self.write("unfinished.json", json.dumps(unfinished))
        self.write("L10N.md", "---\nsources: {'source.json': 'de.json', 'unfinished.json': 'unfinished-de.json'}\ntargets: [de]\n---\n")
        self.git("add", ".")
        self.commit("add active cache writer fixture")
        self.git("push", "--quiet", "origin", "main")

        # Run the actual composite step, including its shell lifetime. Killing
        # the CLI directly misses cancellation leaving the shell's child alive.
        script = self.root / "translate-step.sh"
        script.write_text(self.action_step("Translate changed content"))
        cli = Path(self.env["PATH"].split(os.pathsep)[0]) / "l10n"
        cli.unlink()
        cli.write_text('#!/bin/bash\necho "$$" > "$L10N_TEST_PID"\nexec "$L10N_TEST_BINARY" "$@"\n')
        cli.chmod(0o755)
        pid_file = self.root / "translation.pid"
        self.env.update(L10N_TEST_PID=str(pid_file), L10N_TEST_BINARY=str(BINARY))

        for cancellation in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=cancellation):
                self.blocked.clear()
                self.release.clear()
                checkout = self.fresh_checkout()
                (checkout / ".l10n").mkdir()
                (checkout / ".l10n/pending.json").write_text('{"retired_all": false, "paths": []}')
                env = dict(self.env, L10N_API_KEY="fixture-not-a-secret", L10N_USE_CACHE="false",
                           L10N_JOBS="2",
                           GITHUB_OUTPUT=str(self.root / "step-output"))
                with (self.root / "translation.log").open("w+") as log:
                    process = subprocess.Popen(["bash", "--noprofile", "--norc", "-eo", "pipefail", str(script)],
                                               cwd=checkout, env=env, stdout=log, stderr=log,
                                               start_new_session=True)
                    try:
                        self.assertTrue(self.blocked.wait(15), "second worker never started")
                        cache = checkout / ".l10n/cache"
                        deadline = time.monotonic() + 20
                        while True:
                            count = len(list(cache.glob("*.json")))
                            if count:
                                break
                            self.assertIsNone(process.poll(), log.read())
                            self.assertLess(time.monotonic(), deadline, "cache writer never started")
                            time.sleep(0.001)
                        self.assertLess(count, len(source), "missed active memory writes")
                        process.send_signal(cancellation)
                        process.wait(timeout=5)
                        self.assertNotEqual(process.returncode, 0)
                        with self.assertRaises(ProcessLookupError, msg="translation worker survived shell cancellation"):
                            os.kill(int(pid_file.read_text()), 0)
                        memory = {p.name: p.read_bytes() for p in cache.glob("*.json")}
                        self.assertTrue(memory)
                        self.assertLess(len(memory), len(source), "cancellation missed active writes")
                        for value in memory.values():
                            self.assertIn(json.loads(value), translated_source)
                        self.assertFalse((checkout / "de.json").exists())
                        self.assertFalse((checkout / ".10n/source.json/de.lock").exists())

                        # A real archive, not a directory copy, must be stable and
                        # restorable while the cancelled provider request unwinds.
                        self.release.set()
                        archive = self.root / "recovery.tar"
                        self.command(checkout, "tar", "-cf", str(archive), ".l10n/cache", ".l10n/resume")
                        self.assertEqual(memory, {p.name: p.read_bytes() for p in cache.glob("*.json")})
                        shutil.rmtree(checkout)
                        checkout = self.fresh_checkout()
                        self.command(checkout, "tar", "-xf", str(archive))
                        self.assertEqual(memory, {p.name: p.read_bytes() for p in (checkout / ".l10n/cache").glob("*.json")})
                        before = len(self.calls)
                        result = json.loads(self.translate(checkout, credentials=True).stdout)
                        self.assertEqual(result["cached_units"], len(memory))
                        self.assertEqual(result["resumed_units"], len(source) - len(memory) + 40)
                        self.assertEqual(self.calls[before:], [["Wait for cancellation"]])
                        self.assertEqual(json.loads((checkout / "de.json").read_text()),
                                         translated_source)
                        self.assertEqual(json.loads((checkout / "unfinished-de.json").read_text()),
                                         [s.replace("Welcome", "Willkommen") for s in unfinished])
                        before = len(self.calls)
                        self.assertEqual(json.loads(self.translate(checkout).stdout)["skipped"], 2)
                        self.assertEqual(len(self.calls), before)
                    finally:
                        try:
                            os.killpg(process.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        process.wait()
                        self.release.set()
                        shutil.rmtree(checkout)

    def test_cache_save_checks_tolerate_cancelled_writers(self):
        # A template error in a step condition aborts every later step, so the
        # save conditions must not evaluate hashFiles over a racing workspace.
        action = (REPO / "action.yml").read_text()
        self.assertNotIn("hashFiles(", action)
        for kind, path in (("memory", ".l10n/cache"), ("drafts", ".l10n/resume")):
            self.assertIn(f"steps.saved.outputs.{kind} == 'true'", action)
            self.assertIn(f"path: {path}\n", action)
        script = self.action_step("Find translation memory to save")
        checkout = self.fresh_checkout()
        output = self.root / "saved-output"

        def check():
            output.write_text("")
            self.command(checkout, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", script,
                         env=dict(self.env, GITHUB_OUTPUT=str(output)))
            return dict(line.split("=", 1) for line in output.read_text().splitlines())

        cache, resume = checkout / ".l10n/cache", checkout / ".l10n/resume"
        self.assertEqual(check(), {"memory": "false", "drafts": "false"})
        cache.mkdir(parents=True)
        resume.mkdir()
        (cache / "partial.json.tmp").write_text("{")
        (resume / "nested").mkdir()
        (resume / "nested/draft.json").write_text("[]")
        self.assertEqual(check(), {"memory": "false", "drafts": "false"})
        (resume / "draft.json").write_text("[]")
        self.assertEqual(check(), {"memory": "false", "drafts": "true"})
        # Each kind is independent: an unreadable memory directory saves drafts.
        cache.chmod(0)
        try:
            self.assertEqual(check()["drafts"], "true")
        finally:
            cache.chmod(0o755)

        # Files appear, are renamed, and vanish throughout the check, as when a
        # cancelled CLI's workers unwind. Every check must still succeed.
        stop = threading.Event()

        def churn():
            index = 0
            while not stop.is_set():
                temporary = cache / f"{index}.tmp"
                temporary.write_text('"Hallo"')
                temporary.rename(cache / f"{index}.json")
                (cache / f"{index}.json").unlink()
                index += 1

        writer = threading.Thread(target=churn)
        writer.start()
        try:
            for _ in range(50):
                self.assertIn(check()["memory"], ("true", "false"))
        finally:
            stop.set()
            writer.join()
        (cache / "kept.json").write_text('"Hallo"')
        self.assertEqual(check(), {"memory": "true", "drafts": "true"})

    def test_large_memory_saves_as_one_archive_and_restores_old_layouts(self):
        # actions/cache save overflowed its stack listing ~127k memory files.
        checkout = self.fresh_checkout()
        cache = checkout / ".l10n/cache"
        cache.mkdir(parents=True)
        memory = {f"{index:064x}.json": json.dumps(f"Hallo {index}").encode() for index in range(130_001)}
        for name, value in memory.items():
            (cache / name).write_bytes(value)
        (cache / "partial.json.tmp").write_text("{")
        output = self.root / "step-output"
        env = dict(self.env, GITHUB_OUTPUT=str(output))

        def step(directory, name):
            self.command(directory, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                         self.action_step(name), env=env)

        step(checkout, "Find translation memory to save")
        self.assertIn("memory=true", output.read_text())
        step(checkout, "Pack translation memory")
        # The saved path stays .l10n/cache, so the cache version is unchanged.
        self.assertEqual([p.name for p in cache.iterdir()], ["l10n-memory.tar"])

        restored = self.root / "restored"
        (restored / ".l10n").mkdir(parents=True)
        shutil.copytree(cache, restored / ".l10n/cache")
        step(restored, "Unpack translation memory")
        self.assertEqual(memory, {p.name: p.read_bytes() for p in (restored / ".l10n/cache").iterdir()})

        # Caches saved by earlier versions restore as per-file JSON unchanged,
        # and a cache miss leaves no directory to unpack.
        legacy = self.root / "legacy"
        (legacy / ".l10n/cache").mkdir(parents=True)
        (legacy / ".l10n/cache/a.json").write_text('"Hallo"')
        step(legacy, "Unpack translation memory")
        self.assertEqual([p.name for p in (legacy / ".l10n/cache").iterdir()], ["a.json"])
        empty = self.root / "empty"
        empty.mkdir()
        step(empty, "Unpack translation memory")
        self.assertFalse((empty / ".l10n").exists())

    def test_action_collects_only_routed_paths_after_success_and_retirement(self):
        checkout = self.fresh_checkout()
        (checkout / ".l10n").mkdir()
        pending = checkout / ".l10n/pending.json"
        pending.write_text('{"retired_all": false, "paths": ["pending.txt"]}')
        output = self.root / "step-output"
        translation_output = self.root / "translation-output"
        translation_output.touch()
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret", L10N_USE_CACHE="false",
                   L10N_JOBS="2", GITHUB_OUTPUT=str(translation_output))
        for mode in ("translated", "unchanged", "retired"):
            with self.subTest(mode=mode):
                if mode != "translated":
                    env.pop("L10N_API_KEY", None)
                    before = len(self.calls)
                if mode == "retired":
                    pending.write_text('{"retired_all": true, "paths": ["retired.txt"]}')
                    (checkout / "source.txt").write_text("Uncached source must not run")
                self.command(checkout, "bash", "-eo", "pipefail", "-c",
                             self.action_step("Translate changed content"), env=env)
                self.command(checkout, "bash", "-eo", "pipefail", "-c",
                             self.action_step("Collect translated paths"),
                             env=dict(env, GITHUB_OUTPUT=str(output)))
                lines = output.read_text().splitlines()
                self.assertEqual(lines[-1], lines[0].removeprefix("paths<<"))
                self.assertIn(".10n/**/*.lock", lines[1:-1])
                if mode != "translated":
                    self.assertEqual(len(self.calls), before)
                # Only routed changes are staged: the earlier output stays unstaged once
                # it is no longer reported, while the lock glob always applies.
                self.command(checkout, "git", "add", "--", *lines[1:-1])
                staged = self.command(checkout, "git", "diff", "--cached", "--name-only").stdout.split()
                expected = {".10n/source.txt/de.lock"} | ({"de.txt"} if mode == "translated" else set())
                self.assertEqual(set(staged), expected)
                self.command(checkout, "git", "reset", "--quiet")
                output.unlink()

    def test_action_push_commits_routed_paths_onto_a_moved_branch(self):
        checkout = self.fresh_checkout()
        (checkout / ".l10n").mkdir()
        (checkout / ".l10n/pending.json").write_text('{"retired_all": false, "paths": []}')
        (self.root / "translation-output").touch()
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret", L10N_USE_CACHE="false", L10N_JOBS="1",
                   GITHUB_OUTPUT=str(self.root / "translation-output"))
        self.command(checkout, "bash", "-eo", "pipefail", "-c", self.action_step("Translate changed content"), env=env)
        # A workflow edit outside the routed paths, like Tuist's model frontmatter, stays local.
        (checkout / "L10N.md").write_text((checkout / "L10N.md").read_text() + "\n# local only\n")
        collected = self.root / "collected"
        self.command(checkout, "bash", "-eo", "pipefail", "-c", self.action_step("Collect translated paths"),
                     env=dict(env, GITHUB_OUTPUT=str(collected)))
        paths = "\n".join(collected.read_text().splitlines()[1:-1])
        # Main moves while the run translates; the shallow checkout must rebase onto it.
        self.write("other.txt", "unrelated\n")
        self.git("add", "other.txt")
        self.commit("unrelated change on main")
        self.git("push", "--quiet", "origin", "main")
        moved = self.git("rev-parse", "HEAD")

        def push():
            output = self.root / "push-output"
            output.unlink(missing_ok=True)
            output.touch()
            result = self.command(checkout, "bash", "-eo", "pipefail", "-c", self.action_step("Push translations"),
                                  env=dict(self.env, L10N_PATHS=paths, GITHUB_OUTPUT=str(output),
                                           L10N_COMMIT_AUTHOR="app[bot] <7+app[bot]@users.noreply.github.com>"), check=False)
            return result, output.read_text()

        result, output = push()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        remote = lambda *args: self.command(self.root, "git", "--git-dir", str(self.remote), *args).stdout.strip()
        head = remote("rev-parse", "main")
        self.assertEqual(output, f"commit-sha={head}\n")
        self.assertEqual(remote("rev-parse", "main^"), moved)
        self.assertEqual(remote("log", "-1", "--format=%s", "main"), "chore(l10n): update translations")
        identity = "app[bot] <7+app[bot]@users.noreply.github.com>"
        self.assertEqual(remote("log", "-1", "--format=%an <%ae>|%cn <%ce>", "main"), f"{identity}|{identity}")
        self.assertEqual(set(remote("diff", "--name-only", "main^", "main").split()), {"de.txt", ".10n/source.txt/de.lock"})
        self.assertEqual(remote("show", "main:de.txt"), self.source.replace("Hello", "Hallo").strip())
        self.assertIn("L10N.md", self.command(checkout, "git", "status", "--porcelain").stdout)

        # Nothing left to commit: no new commit and no output.
        result, output = push()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("nothing to push", result.stdout)
        self.assertEqual((output, remote("rev-parse", "main")), ("", head))

        # A rejected push that is not a moved branch fails at once and names credentials.
        hook = self.remote / "hooks/pre-receive"
        hook.write_text("#!/bin/sh\nexit 1\n")
        hook.chmod(0o755)
        remote("config", "core.hooksPath", str(hook.parent))
        (checkout / "de.txt").write_text("Manually routed change\n")
        result, output = push()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("credentials may push", result.stdout)
        self.assertEqual((output, remote("rev-parse", "main")), ("", head))

    def test_git_authenticates_with_a_scoped_github_app_token(self):
        keys = self.root / "keys"
        keys.mkdir()
        self.command(keys, "openssl", "genrsa", "-out", "app.pem", "2048")
        self.command(keys, "openssl", "rsa", "-in", "app.pem", "-pubout", "-out", "public.pem")
        seen = {}

        class GitHub(BaseHTTPRequestHandler):
            def reply(self, status, body=None):
                self.send_response(status)
                self.end_headers()
                if body is not None:
                    self.wfile.write(json.dumps(body).encode())

            def verify_jwt(self):
                header, claims, signature = self.headers["Authorization"].removeprefix("Bearer ").split(".")
                pad = lambda part: part + "=" * (-len(part) % 4)
                (keys / "message").write_text(f"{header}.{claims}")
                (keys / "signature").write_bytes(base64.urlsafe_b64decode(pad(signature)))
                verified = subprocess.run(["openssl", "dgst", "-sha256", "-verify", "public.pem",
                                           "-signature", "signature", "message"], cwd=keys, capture_output=True)
                seen.setdefault("jwt", []).append(
                    (verified.returncode, json.loads(base64.urlsafe_b64decode(pad(claims)))["iss"]))

            def do_GET(self):
                if self.path == "/repos/fixture/repository/installation":
                    self.verify_jwt()
                    return self.reply(200, {"id": 7})
                seen.setdefault("git", []).append(self.headers.get_all("Authorization"))
                self.reply(404)

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path != "/app/installations/7/access_tokens":
                    return self.reply(404)
                self.verify_jwt()
                seen["scope"] = body
                self.reply(201, {"token": "ghs_fixture-installation-token", "expires_at": "2099-01-01T00:00:00Z"})

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), GitHub)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        origin = f"http://127.0.0.1:{server.server_port}"
        env = dict(self.env, GITHUB_API_URL=origin, GITHUB_SERVER_URL=origin,
                   L10N_GITHUB_APP_CLIENT_ID="Iv23fixture",
                   L10N_GITHUB_APP_PRIVATE_KEY=(keys / "app.pem").read_text(),
                   # A stale checkout header must be replaced, not sent alongside.
                   GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0=f"http.{origin}/.extraheader",
                   GIT_CONFIG_VALUE_0="AUTHORIZATION: basic c3RhbGU=")
        result = self.command(self.work, "l10n", "git", "ls-remote", f"{origin}/fixture/repository.git",
                              env=env, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("ghs_fixture", result.stdout + result.stderr)
        self.assertEqual(seen["jwt"], [(0, "Iv23fixture"), (0, "Iv23fixture")])
        self.assertEqual(seen["scope"], {"repositories": ["repository"], "permissions": {"contents": "write"}})
        sent = seen["git"][0]
        self.assertEqual(len(sent), 1, sent)
        self.assertEqual(sent[0], "basic " + base64.b64encode(b"x-access-token:ghs_fixture-installation-token").decode())
        # The pull request branch push gets the same App token.
        result = self.command(self.work, "l10n", "app-token", env=env)
        self.assertEqual(result.stdout, "ghs_fixture-installation-token\n")
        # Without App credentials there is no fallback to another identity.
        result = self.command(self.work, "l10n", "app-token", env=dict(self.env, GH_TOKEN="ghp_other"),
                              check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("ghp_other", result.stdout)
        # Half-configured credentials fail instead of silently pushing as someone else.
        half = dict(self.env, L10N_GITHUB_APP_CLIENT_ID="Iv23fixture")
        result = self.command(self.work, "l10n", "git", "status", env=half, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("or neither", result.stderr)

    def test_action_collects_thousands_of_paths_in_few_exact_pathspecs(self):
        # Tuist's run 51980519771 changed about 4,800 outputs and locks, and
        # create-pull-request could not start with them in one 470 KB input.
        checkout = self.fresh_checkout()
        locales = [f"l{index:02}" for index in range(40)]
        names = [f"catalog_{index:03}.po" for index in range(60)]
        wanted = [f"server/priv/gettext/{locale}/LC_MESSAGES/{name}" for locale in locales for name in names]
        wanted += [f".10n/server/priv/gettext/{name}/{locale}.lock" for locale in locales for name in names]
        # A deleted tracked output is also a routed change.
        self.write("docs/ja/guide.md", "old\n")
        self.write("docs/ja/notes.md", "kept\n")
        self.git("add", "docs")
        self.commit("add docs outputs")
        self.git("push", "--quiet", "origin", "main")
        shutil.rmtree(checkout)
        checkout = self.fresh_checkout()
        (checkout / "docs/ja/guide.md").unlink()
        wanted.append("docs/ja/guide.md")
        for path in wanted:
            if path.startswith("docs/"):
                continue
            target = checkout / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("translated\n")
        # Unrelated changes beside, above and inside routed directories stay out.
        unrelated = ["server/priv/gettext/l07/LC_MESSAGES/scratch.txt", "server/priv/gettext/default.pot",
                     "server/lib/app.ex", "docs/ja/notes.md", "unrelated.txt"]
        for path in unrelated:
            target = checkout / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("not a translation\n")
        (checkout / ".l10n").mkdir()
        (checkout / ".l10n/pending.json").write_text(json.dumps({"retired_all": False, "paths": wanted[:100] + ["missing.po"]}))
        (checkout / ".l10n/report.json").write_text(json.dumps({"changed": wanted[100:]}))
        output = self.root / "large-output"
        self.command(checkout, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     self.action_step("Collect translated paths"), env=dict(self.env, GITHUB_OUTPUT=str(output)))
        lines = output.read_text().splitlines()
        self.assertEqual(lines[-1], lines[0].removeprefix("paths<<"))
        pathspecs = lines[1:-1]
        self.assertGreater(len("\n".join(wanted)), 128 * 1024)
        self.assertLess(len("\n".join(pathspecs).encode()), 8 * 1024)
        self.assertIn(".10n", pathspecs)
        self.assertIn("server/priv/gettext/l00", pathspecs)
        self.assertIn("server/priv/gettext/l07/LC_MESSAGES/catalog_000.po", pathspecs)
        self.assertIn("docs/ja/guide.md", pathspecs)
        self.command(checkout, "git", "add", "--", *pathspecs)
        staged = self.command(checkout, "git", "diff", "--cached", "--name-only", "--no-renames").stdout.splitlines()
        self.assertEqual(sorted(staged), sorted(wanted))

    def test_cancelled_file_resumes_drafts_on_a_fresh_runner(self):
        source = [f"Hello {index}" for index in range(40)] + ["Wait for cancellation"]
        self.write("source.json", json.dumps(source))
        self.write("L10N.md", "---\nsources: {'source.json': 'de.json'}\ntargets: [de]\n---\n")
        self.git("add", ".")
        self.commit("add unfinished file fixture")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret")
        process = subprocess.Popen(["l10n", "translate"], cwd=checkout, env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.assertTrue(self.blocked.wait(15), "second batch never started")
            process.terminate()
            process.communicate(timeout=10)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
            self.release.set()
        self.assertFalse((checkout / "de.json").exists())
        self.assertFalse((checkout / ".10n/source.json/de.lock").exists())
        self.assertFalse((checkout / ".l10n/cache").exists())
        # Emulate Actions saving only unfinished drafts across runner replacement.
        saved = self.root / "saved-drafts"
        shutil.copytree(checkout / ".l10n/resume", saved)
        shutil.rmtree(checkout)
        checkout = self.fresh_checkout()
        shutil.copytree(saved, checkout / ".l10n/resume")
        before = len(self.calls)
        summary = json.loads(self.translate(checkout, credentials=True).stdout)
        self.assertEqual(summary["resumed_units"], 40)
        self.assertEqual(summary["translated_units"], 1)
        self.assertEqual(self.calls[before:], [["Wait for cancellation"]])
        self.assertEqual(json.loads((checkout / "de.json").read_text()),
                         [text.replace("Hello", "Hallo") for text in source])
        before = len(self.calls)
        self.assertEqual(json.loads(self.translate(checkout).stdout)["skipped"], 1)
        self.assertEqual(len(self.calls), before)

    def test_checkpoint_publication_failure_stops_before_next_file(self):
        self.write("z/source.txt", "Hello again\n")
        self.write("L10N.md", "---\nsources: {'source.txt': 'de.txt', 'z/source.txt': 'z/de.txt'}\ntargets: [de]\n---\n")
        self.git("add", ".")
        self.commit("add publication failure fixture")
        self.git("push", "--quiet", "origin", "main")
        hook = self.remote / "hooks/pre-receive"
        hook.write_text("#!/bin/sh\nexit 1\n")
        hook.chmod(0o755)
        self.command(self.root, "git", "--git-dir", str(self.remote), "config", "core.hooksPath", str(hook.parent))
        checkout = self.fresh_checkout()
        before = len(self.calls)
        result = self.command(checkout, "l10n", "translate", "--checkpoint-branch", "l10n/translations",
                              env=dict(self.env, L10N_API_KEY="fixture-not-a-secret"), check=False)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("file checkpoint failed", result.stderr)
        self.assertIn("remote policy or hook rejected", result.stderr)
        self.assertNotIn("check repository write access", result.stderr)
        self.assertEqual(len(self.calls), before + 1)
        self.assertFalse((checkout / ".10n").exists())
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Before"))
        # A repository validator rejecting a candidate must not checkpoint it.
        hook.write_text("#!/bin/sh\nexit 0\n")
        config = checkout / "L10N.md"
        config.write_text(config.read_text().replace("targets: [de]", "targets: [de]\nretries: 0\nvalidation: ['false']"))
        invalid = self.command(checkout, "l10n", "translate", "--checkpoint-branch", "l10n/translations",
                               env=dict(self.env, L10N_API_KEY="fixture-not-a-secret"), check=False)
        self.assertNotEqual(invalid.returncode, 0)
        self.assertIn("repository validation command rejected", invalid.stderr)
        self.assertEqual(self.command(checkout, "git", "ls-remote", "origin", "refs/heads/l10n/translations-checkpoints").stdout, "")

    def test_checkpoint_push_retries_transient_errors_but_not_authorization(self):
        record = {
            "lock": json.loads(self.lock),
            "output": self.source.replace("Hello", "Hallo"),
            "units": {p.stem: json.loads(p.read_text()) for p in (self.work / ".l10n/cache").glob("*.json")},
        }
        hook = self.remote / "hooks/pre-receive"
        self.command(self.root, "git", "--git-dir", str(self.remote), "config", "core.hooksPath", str(hook.parent))
        checkout = self.fresh_checkout()
        for status in (403, 503):
            with self.subTest(status=status):
                attempts = self.root / f"attempts-{status}"
                hook.write_text(
                    "#!/usr/bin/env python3\nimport pathlib, sys\n"
                    f"path = pathlib.Path({str(attempts)!r})\n"
                    "count = int(path.read_text()) + 1 if path.exists() else 1\n"
                    "path.write_text(str(count))\n"
                    "if count == 1:\n"
                    f"    print('RPC failed; HTTP {status}; https://user:fixture-secret@example.invalid/private', file=sys.stderr)\n"
                    "    sys.exit(1)\n"
                )
                hook.chmod(0o755)
                result = subprocess.run(CHECKPOINT, cwd=checkout,
                                        env=self.env, input=json.dumps(record), text=True, capture_output=True)
                self.assertNotIn("fixture-secret", result.stderr)
                self.assertNotIn("example.invalid", result.stderr)
                self.assertIn(f"HTTP {status}", result.stderr)
                if status == 403:
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(attempts.read_text(), "1")
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(attempts.read_text(), "2")
                    head = self.command(checkout, "git", "rev-parse", "refs/l10n/checkpoints").stdout.strip()
                    paths = self.command(checkout, "git", "ls-tree", "-r", "--name-only", head).stdout.splitlines()
                    self.assertEqual(len(paths), 1)
                    restored = json.loads(self.command(checkout, "git", "show", f"{head}:{paths[0]}").stdout)
                    self.assertEqual(restored, record)
                    self.assertEqual(self.command(checkout, "git", "rev-list", "--count", head).stdout.strip(), "1")

    def test_checkpoint_transport_codes_and_unknown_failures_are_private(self):
        record = {
            "lock": json.loads(self.lock),
            "output": self.source.replace("Hello", "Hallo"),
            "units": {p.stem: json.loads(p.read_text()) for p in (self.work / ".l10n/cache").glob("*.json")},
        }
        checkout = self.fresh_checkout()
        hooks = checkout / ".git/hooks"
        hook = hooks / "pre-push"
        self.command(checkout, "git", "config", "core.hooksPath", str(hooks))
        for index, (diagnostic, expected, attempts_expected, succeeds) in enumerate((
            ("RPC failed; curl 60 SSL certificate problem", "Git transport error (curl 60)", 1, False),
            ("unknown private rejection", "unclassified Git rejection (exit status: 1;", 1, False),
            ("RPC failed; curl 52 Empty reply from server", "Git transport error (curl 52)", 5, False),
            ("RPC failed; curl 92 HTTP/2 stream 0 was not closed cleanly: INTERNAL_ERROR", "Git transport error (curl 92)", 2, True),
        )):
            with self.subTest(diagnostic=diagnostic):
                attempts = self.root / f"transport-attempts-{index}"
                hook.write_text(
                    "#!/usr/bin/env python3\nimport pathlib, sys\n"
                    f"path = pathlib.Path({str(attempts)!r})\n"
                    "count = int(path.read_text()) + 1 if path.exists() else 1\n"
                    "path.write_text(str(count))\n"
                    f"if count <= {attempts_expected - int(succeeds)}:\n"
                    f"    print({diagnostic!r} + '; https://user:fixture-secret@example.invalid/private', file=sys.stderr)\n"
                    "    sys.exit(1)\n"
                )
                hook.chmod(0o755)
                result = subprocess.run(CHECKPOINT, cwd=checkout, env=self.env,
                                        input=json.dumps(record), text=True, capture_output=True)
                self.assertIn(expected, result.stderr)
                self.assertEqual(attempts.read_text(), str(attempts_expected))
                for private in (diagnostic, "fixture-secret", "example.invalid", "user:"):
                    self.assertNotIn(private, result.stderr)
                if succeeds:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    head = self.command(checkout, "git", "rev-parse", "refs/l10n/checkpoints").stdout.strip()
                    paths = self.command(checkout, "git", "ls-tree", "-r", "--name-only", head).stdout.splitlines()
                    self.assertEqual(len(paths), 1)
                    self.assertEqual(json.loads(self.command(checkout, "git", "show", f"{head}:{paths[0]}").stdout), record)
                else:
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertEqual(self.command(checkout, "git", "ls-remote", "origin", "refs/heads/l10n/translations-checkpoints").stdout, "")
                    if index == 1:
                        self.assertRegex(result.stderr, r"stdout: \d+ bytes; stderr: \d+ bytes")

    def test_concurrent_checkpoints_append_without_clobbering_same_input(self):
        record = {
            "lock": json.loads(self.lock),
            "output": self.source.replace("Hello", "Hallo"),
            "units": {p.stem: json.loads(p.read_text()) for p in (self.work / ".l10n/cache").glob("*.json")},
        }
        alternative = json.loads(json.dumps(record))
        alternative["output"] = self.source.replace("Hello", "Guten Tag")
        alternative["lock"]["output_hash"] = hashlib.sha256(alternative["output"].encode()).hexdigest()
        alternative["units"] = {key: value.replace("Hallo", "Guten Tag") for key, value in record["units"].items()}
        checkouts, processes = [], []
        barrier = self.root / "barrier"
        barrier.mkdir()
        for index, payload in enumerate((record, alternative)):
            checkout = self.root / f"writer-{index}"
            self.command(self.root, "git", "clone", "--quiet", "--branch", "main", self.remote.as_uri(), str(checkout))
            hooks = checkout / ".git/hooks"
            hook = hooks / "pre-push"
            hook.write_text(
                "#!/usr/bin/env python3\nimport os, pathlib, time\n"
                f"barrier = pathlib.Path({str(barrier)!r})\n"
                "(barrier / os.environ['WRITER']).touch()\n"
                "deadline = time.monotonic() + 15\n"
                "while len(list(barrier.iterdir())) < 2:\n"
                "    if time.monotonic() > deadline: raise SystemExit(1)\n"
                "    time.sleep(0.01)\n"
            )
            hook.chmod(0o755)
            self.command(checkout, "git", "config", "core.hooksPath", str(hooks))
            process = subprocess.Popen(CHECKPOINT, cwd=checkout,
                                       env=dict(self.env, WRITER=str(index)), stdin=subprocess.PIPE,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            processes.append(process)
            checkouts.append(checkout)
            process.stdin.write(json.dumps(payload).encode())
            process.stdin.close()
            process.stdin = None
        try:
            for process in processes:
                stdout, stderr = process.communicate(timeout=25)
                self.assertEqual(process.returncode, 0, (stdout + stderr).decode())
        finally:
            for process in processes:
                if process.poll() is None:
                    process.kill()
                    process.communicate()
        checkout = checkouts[0]
        self.command(checkout, "git", "fetch", "origin",
                     "+refs/heads/l10n/translations-checkpoints:refs/l10n/checkpoints")
        paths = self.command(checkout, "git", "ls-tree", "-r", "--name-only", "refs/l10n/checkpoints").stdout.splitlines()
        self.assertEqual(len(paths), 2)
        outputs = {json.loads(self.command(checkout, "git", "show", f"refs/l10n/checkpoints:{path}").stdout)["output"] for path in paths}
        self.assertEqual(outputs, {record["output"], alternative["output"]})
        self.assertEqual(self.command(checkout, "git", "rev-list", "--count", "refs/l10n/checkpoints").stdout.strip(), "2")
        record["lock"]["translated_at"] = "a later generation"
        replay = subprocess.run(CHECKPOINT, cwd=checkout, env=self.env,
                                input=json.dumps(record), text=True, capture_output=True)
        self.assertEqual(replay.returncode, 0, replay.stderr)
        self.assertEqual(self.command(checkout, "git", "rev-parse", "refs/l10n/checkpoints").stdout.strip(),
                         self.command(checkout, "git", "ls-remote", "origin", "refs/heads/l10n/translations-checkpoints").stdout.split()[0])
        self.assertEqual(self.command(checkout, "git", "rev-list", "--count", "refs/l10n/checkpoints").stdout.strip(), "2")
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_native_checkpoints_restore_and_deduplicate_published_unicode_records(self):
        output = '翻譯 🌍\nTabs\tand "quotes" and \\slashes\x7f\n'
        lock = json.loads(self.lock)
        lock["output_hash"] = hashlib.sha256(output.encode()).hexdigest()
        # Deliberately reverse key order; Python's published identity sorts keys
        # and escapes both BMP characters and surrogate pairs for emoji.
        units = {"f" * 64: "🌍\x7f", "0" * 64: "翻譯\n"}
        record = {"lock": lock, "output": output, "units": units}
        identity = [lock["hash"], lock["output_path"], output, units]
        key = hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()
        self.git("checkout", "--quiet", "--orphan", "l10n/translations-checkpoints")
        self.git("rm", "--quiet", "-r", "--cached", ".")
        self.write(f"records/{key}.json", json.dumps(record))
        self.git("add", "records")
        self.commit("published checkpoint fixture")
        self.git("push", "--quiet", "origin", "l10n/translations-checkpoints")
        before = self.git("rev-parse", "HEAD")
        checkout = self.fresh_checkout()
        self.command(checkout, "l10n", "checkpoint", "restore")
        for key, value in units.items():
            self.assertEqual(json.loads((checkout / f".l10n/cache/{key}.json").read_text()), value)
        record["lock"]["translated_at"] = "new provenance must not duplicate work"
        replay = subprocess.run(CHECKPOINT, cwd=checkout, env=self.env,
                                input=json.dumps(record, ensure_ascii=False), text=True, capture_output=True)
        self.assertEqual(replay.returncode, 0, replay.stderr)
        after = self.command(checkout, "git", "ls-remote", "origin", "refs/heads/l10n/translations-checkpoints").stdout.split()[0]
        self.assertEqual(after, before)

    def test_repaired_duplicate_markdown_unit_checkpoint_replays_without_inference(self):
        doc = (
            "- **Defining your own macro** as part of your project.\n\n"
            "### Defining your own macro {#defining-your-own-macro}\n"
        )
        self.write("dependencies.md", doc)
        self.write("L10N.md", "---\nsources: {'dependencies.md': 'de.md'}\ntargets: [de]\nretries: 2\n---\n")
        self.git("add", "dependencies.md", "L10N.md")
        self.commit("add duplicate markdown unit fixture")
        self.git("push", "--quiet", "origin", "main")

        # Seed an older checkpoint whose shared unit key ends with a space:
        # valid in the heading, invalid inside strong emphasis.
        seed = self.fresh_checkout()
        self.translate(seed, credentials=True)
        poisoned_key = None
        for path in (seed / ".l10n/cache").glob("*.json"):
            if json.loads(path.read_text()) == "Defining your own macro":
                poisoned_key = path.stem
                path.write_text(json.dumps("Defining your own macro. "))
        self.assertIsNotNone(poisoned_key)
        old_units = {p.stem: json.loads(p.read_text()) for p in (seed / ".l10n/cache").glob("*.json")}
        old_lock = json.loads((seed / ".10n/dependencies.md/de.lock").read_text())
        old_lock["translated_at"] = "2026-12-07T03:03:48Z"
        old_record = {"lock": old_lock, "output": (seed / "de.md").read_text(), "units": old_units}
        published = subprocess.run(CHECKPOINT, cwd=seed, env=self.env,
                                   input=json.dumps(old_record), text=True, capture_output=True)
        self.assertEqual(published.returncode, 0, published.stderr)
        shutil.rmtree(seed)

        # First run restores the old checkpoint, repairs the failing shared unit
        # once, updates local memory, and publishes a new checkpoint record.
        run1 = self.fresh_checkout()
        self.command(run1, "l10n", "checkpoint", "restore")
        before = len(self.calls)
        env = dict(self.env, L10N_API_KEY="fixture-not-a-secret")
        result = self.command(run1, "l10n", "translate", "--checkpoint-branch", "l10n/translations", env=env)
        self.assertIn("invalid translation unit 1: translation changed Markdown structure", result.stderr)
        self.assertEqual(len(self.calls) - before, 1)
        self.assertFalse(json.loads((run1 / f".l10n/cache/{poisoned_key}.json").read_text()).endswith(" "))

        # Warm-cache replay on a fresh checkout must succeed with zero provider calls.
        warm = self.root / "warm-replay"
        self.command(self.root, "git", "clone", "--quiet", "--depth=1", "--branch", "main",
                     self.remote.as_uri(), str(warm))
        shutil.copytree(run1 / ".l10n/cache", warm / ".l10n/cache")
        self.command(warm, "l10n", "checkpoint", "restore")
        before = len(self.calls)
        warm_summary = json.loads(self.translate(warm).stdout)
        self.assertEqual(warm_summary["translated_units"], 0)
        self.assertEqual(len(self.calls), before)

        # Fresh checkpoint-only restore (no actions/cache) must prefer the newer
        # repaired checkpoint over the older poisoned record on the same branch.
        fresh = self.root / "checkpoint-only-replay"
        self.command(self.root, "git", "clone", "--quiet", "--depth=1", "--branch", "main",
                     self.remote.as_uri(), str(fresh))
        self.command(fresh, "l10n", "checkpoint", "restore")
        self.assertFalse(json.loads((fresh / f".l10n/cache/{poisoned_key}.json").read_text()).endswith(" "))
        before = len(self.calls)
        fresh_summary = json.loads(self.translate(fresh).stdout)
        self.assertEqual(fresh_summary["translated_units"], 0)
        self.assertEqual(len(self.calls), before)
        shutil.rmtree(run1)
        shutil.rmtree(warm)
        shutil.rmtree(fresh)

    def test_rejects_changed_lock_ownership(self):
        self.git("switch", "--quiet", "l10n/translations")
        lock = json.loads(self.lock)
        lock["output_path"] = "unrelated.txt"
        self.write(".10n/source.txt/de.lock", json.dumps(lock))
        self.git("add", ".10n")
        self.commit("change lock ownership")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        checkout = self.fresh_checkout()
        rejected = self.recover(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("changed lock ownership", rejected.stderr)
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_rejects_old_output_repurposed_as_a_source_on_main(self):
        self.git("rm", "source.txt")
        self.write("L10N.md", "---\nsources: {'de.txt': 'fr.txt'}\ntargets: [fr]\n---\n")
        self.git("add", "L10N.md")
        self.commit("repurpose old output as a source")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        rejected = self.recover(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("current base changed translation ownership", rejected.stderr)
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Before"))
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_rejects_symlink_translation(self):
        self.git("switch", "--quiet", "l10n/translations")
        (self.work / "de.txt").unlink()
        (self.work / "de.txt").symlink_to("source.txt")
        self.git("add", "de.txt")
        self.commit("symlink output")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        checkout = self.fresh_checkout()
        rejected = self.recover(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("non-regular file", rejected.stderr)
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_restored_new_output_cannot_become_a_main_source(self):
        self.write("L10N.md", "---\nsources: {'source.txt': 'new.txt'}\ntargets: [de]\n---\n")
        self.git("add", "L10N.md")
        self.commit("change output mapping")
        self.git("push", "--quiet", "origin", "main")
        self.git("switch", "--quiet", "-C", "l10n/translations", "main")
        self.translate(self.work, credentials=True)
        self.git("add", "new.txt", ".10n")
        self.commit("generate new output")
        self.git("push", "--quiet", "--force", "origin", "l10n/translations")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        self.git("rm", "source.txt")
        self.write("L10N.md", "---\nsources: {'new.txt': 'fr.txt'}\ntargets: [fr]\n---\n")
        self.git("add", "L10N.md")
        self.commit("repurpose prospective output as a source")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        rejected = self.recover(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("current base changed translation ownership", rejected.stderr)
        self.assertFalse((checkout / "new.txt").exists())
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_rejects_unrelated_changes_before_applying_translations(self):
        self.git("switch", "--quiet", "l10n/translations")
        self.write("unexpected.txt", "not a translation\n")
        self.git("add", "unexpected.txt")
        self.commit("unrelated edit")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        checkout = self.fresh_checkout()
        rejected = self.recover(checkout, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("non-translation path", rejected.stderr)
        self.assertFalse((checkout / "unexpected.txt").exists())
        self.assertEqual(self.command(checkout, "git", "status", "--porcelain").stdout, "")

    def test_no_open_pr_does_not_restore_an_old_branch(self):
        self.fixture.write_text("[]")
        checkout = self.fresh_checkout()
        self.recover(checkout)
        self.assertEqual(json.loads((checkout / ".l10n/pending.json").read_text())["paths"], [])
        self.assertEqual((checkout / "de.txt").read_text(), self.source.replace("Hello", "Before"))

    def test_pending_source_retirement_replays_output_and_lock_deletions(self):
        self.git("merge", "--ff-only", "l10n/translations")
        self.write("keep.json", '{"message":"Hello"}\n')
        self.write("L10N.md", "---\nsources: {'source.txt': 'de.txt', 'keep.json': 'de.json'}\ntargets: [de]\n---\n")
        self.translate(self.work, credentials=True)
        self.git("add", ".")
        self.commit("add another source")
        self.git("rm", "source.txt")
        self.commit("remove source")
        self.git("push", "--quiet", "origin", "main")
        self.git("switch", "--quiet", "l10n/translations")
        self.git("merge", "--ff-only", "main")
        self.translate(self.work)
        self.git("add", "--update")
        self.commit("retire removed source")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        self.write("keep.json", '{"message":"Welcome"}\n')
        self.git("add", "keep.json")
        self.commit("update remaining source")
        self.git("push", "--quiet", "origin", "main")
        checkout = self.fresh_checkout()
        self.recover(checkout)
        self.assertFalse((checkout / "de.txt").exists())
        self.assertFalse((checkout / ".10n/source.txt/de.lock").exists())
        report = json.loads(self.translate(checkout, credentials=True).stdout)
        paths = json.loads((checkout / ".l10n/pending.json").read_text())["paths"] + report["changed"]
        self.command(checkout, "git", "add", "--all", "--", *paths)
        staged = self.command(checkout, "git", "diff", "--cached", "--name-only").stdout.splitlines()
        self.assertEqual(set(staged), {"de.txt", ".10n/source.txt/de.lock", "de.json", ".10n/keep.json/de.lock"})
        self.assertEqual(json.loads((checkout / "de.json").read_text()), {"message": "Willkommen"})
        self.assertEqual(len(self.calls), 3)

    def test_last_source_retirement_and_deletions_already_applied_on_main(self):
        self.git("merge", "--ff-only", "l10n/translations")
        self.git("rm", "source.txt")
        self.commit("remove last source")
        self.git("push", "--quiet", "origin", "main")
        self.git("switch", "--quiet", "l10n/translations")
        self.git("merge", "--ff-only", "main")
        self.translate(self.work)
        self.git("add", "--update")
        self.commit("retire last source")
        self.publish_pending()
        self.git("switch", "--quiet", "main")
        for applied in (False, True):
            with self.subTest(already_applied=applied):
                if applied:
                    self.git("rm", "de.txt", ".10n/source.txt/de.lock")
                    self.commit("retire independently on main")
                    self.git("push", "--quiet", "origin", "main")
                checkout = self.fresh_checkout()
                self.recover(checkout)
                report = json.loads((checkout / ".l10n/pending.json").read_text())
                self.assertTrue(report["retired_all"])
                self.assertFalse((checkout / "de.txt").exists())
                if applied:
                    self.assertEqual(report["paths"], [])
                else:
                    self.command(checkout, "git", "add", "--all", "--", *report["paths"])
                    staged = self.command(checkout, "git", "diff", "--cached", "--name-only").stdout.splitlines()
                    self.assertEqual(set(staged), {"de.txt", ".10n/source.txt/de.lock"})
                shutil.rmtree(checkout)

    def test_checkpoint_restore_cancellation_stops_writer_before_pack(self):
        # Publish a large checkpoint record so `l10n checkpoint restore` actively
        # writes into .l10n/cache when runner cancellation arrives.
        units = {f"{index:064x}": f"Hallo {index}" for index in range(6000)}
        lock = json.loads(self.lock)
        record = json.dumps({"lock": lock, "output": self.source.replace("Hello", "Hallo"), "units": units})
        publish = subprocess.run(
            [*CHECKPOINT, "--branch", "l10n/translations"],
            cwd=self.work, env=self.env, input=record, text=True, capture_output=True,
        )
        self.assertEqual(publish.returncode, 0, publish.stdout + publish.stderr)

        restore_script = self.root / "restore-checkpoints.sh"
        restore_script.write_text(self.action_step("Restore durable file checkpoints"))
        self.assertIn("exec l10n recover", self.action_step("Recover pending translation pull request"))
        pack_script = self.action_step("Pack translation memory")
        unpack_script = self.action_step("Unpack translation memory")
        find_script = self.action_step("Find translation memory to save")

        cli = Path(self.env["PATH"].split(os.pathsep)[0]) / "l10n"
        cli.unlink()
        cli.write_text('#!/bin/bash\necho "$$" > "$L10N_TEST_PID"\nexec "$L10N_TEST_BINARY" "$@"\n')
        cli.chmod(0o755)
        pid_file = self.root / "restore.pid"

        for cancellation in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=cancellation):
                if pid_file.exists():
                    pid_file.unlink()
                checkout = self.fresh_checkout()
                cache = checkout / ".l10n/cache"
                step_output = self.root / "restore-step-output"
                step_output.write_text("")
                env = dict(
                    self.env,
                    L10N_TEST_PID=str(pid_file),
                    L10N_TEST_BINARY=str(BINARY),
                    GITHUB_OUTPUT=str(step_output),
                )
                process = subprocess.Popen(
                    ["bash", "--noprofile", "--norc", "-eo", "pipefail", str(restore_script)],
                    cwd=checkout, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                    text=True, start_new_session=True,
                )
                try:
                    deadline = time.monotonic() + 15
                    while True:
                        if cache.is_dir() and any(cache.glob("*.json")):
                            break
                        self.assertIsNone(process.poll(), "checkpoint restore exited before cancellation")
                        self.assertLess(time.monotonic(), deadline, "checkpoint restore never started writing")
                        time.sleep(0.001)
                    process.send_signal(cancellation)
                    process.wait(timeout=5)
                    self.assertNotEqual(process.returncode, 0)
                    with self.assertRaises(ProcessLookupError, msg="checkpoint restore survived shell cancellation"):
                        os.kill(int(pid_file.read_text().strip()), 0)

                    # Packing immediately after cancellation must succeed and keep every written unit.
                    expected = {p.name: p.read_bytes() for p in cache.glob("*.json")}
                    self.assertTrue(expected)
                    self.command(checkout, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                                 find_script, env=env)
                    self.assertIn("memory=true", step_output.read_text())
                    self.command(checkout, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                                 pack_script, env=env)
                    self.assertEqual([p.name for p in cache.iterdir()], ["l10n-memory.tar"])
                    restored = self.root / f"restored-cancel-{cancellation.value}"
                    (restored / ".l10n").mkdir(parents=True)
                    shutil.copytree(cache, restored / ".l10n/cache")
                    self.command(restored, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                                 unpack_script, env=env)
                    self.assertEqual(expected, {p.name: p.read_bytes() for p in (restored / ".l10n/cache").iterdir()})
                finally:
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    process.wait()
                    if process.stdout:
                        process.stdout.close()
                    shutil.rmtree(checkout, ignore_errors=True)

    def test_pack_and_unpack_tolerate_late_writer_and_preserve_coexisting_entries(self):
        pack_script = self.action_step("Pack translation memory")
        unpack_script = self.action_step("Unpack translation memory")

        # 1. A late writer recreating .l10n/cache between mv and mkdir must not
        # fail packing or lose either packed entries or late-written entries.
        checkout = self.fresh_checkout()
        cache = checkout / ".l10n/cache"
        cache.mkdir(parents=True)
        initial = {f"{index:064x}.json": json.dumps(f"Hallo {index}").encode() for index in range(2500)}
        for name, value in initial.items():
            (cache / name).write_bytes(value)

        stop = threading.Event()
        late_written = {}

        def late_writer():
            index = 0
            while not stop.is_set():
                cache.mkdir(parents=True, exist_ok=True)
                name = f"1{index:063x}.json"
                value = json.dumps(f"Late {index}").encode()
                tmp = cache / f".{name}.tmp"
                try:
                    tmp.write_bytes(value)
                    tmp.rename(cache / name)
                    late_written[name] = value
                except FileNotFoundError:
                    tmp.unlink(missing_ok=True)
                index += 1

        writer = threading.Thread(target=late_writer)
        writer.start()
        try:
            self.command(checkout, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                         pack_script, env=self.env)
        finally:
            stop.set()
            writer.join()

        self.assertTrue((cache / "l10n-memory.tar").is_file())
        saved_late = {p.name: p.read_bytes() for p in cache.glob("*.json")}
        restored = self.root / "restored-race"
        (restored / ".l10n").mkdir(parents=True)
        shutil.copytree(cache, restored / ".l10n/cache")
        self.command(restored, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     unpack_script, env=self.env)
        unpacked = {p.name: p.read_bytes() for p in (restored / ".l10n/cache").iterdir()}
        self.assertNotIn("l10n-memory.tar", unpacked)
        for name, value in initial.items():
            self.assertEqual(unpacked.get(name), value)
        for name, value in saved_late.items():
            self.assertEqual(unpacked.get(name), value)

        # 2. When l10n-memory.tar and per-file JSON coexist (either on restore
        # or after a cancelled mid-unpack before pack), per-file JSON wins over
        # older archive copies while keeping all other archive entries.
        base_dir = self.root / "coexist-src"
        (base_dir / ".l10n/cache").mkdir(parents=True)
        (base_dir / ".l10n/cache/kept.json").write_text('"FromArchive"')
        (base_dir / ".l10n/cache/repaired.json").write_text('"StaleArchive"')
        self.command(base_dir, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     pack_script, env=self.env)
        archive_bytes = (base_dir / ".l10n/cache/l10n-memory.tar").read_bytes()

        # Unpack precedence: per-file repaired.json and late.json win over tar.
        unpack_dir = self.root / "coexist-unpack"
        (unpack_dir / ".l10n/cache").mkdir(parents=True)
        (unpack_dir / ".l10n/cache/l10n-memory.tar").write_bytes(archive_bytes)
        (unpack_dir / ".l10n/cache/repaired.json").write_text('"RepairedPerFile"')
        (unpack_dir / ".l10n/cache/late.json").write_text('"LatePerFile"')
        self.command(unpack_dir, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     unpack_script, env=self.env)
        self.assertEqual(
            {p.name: p.read_text() for p in (unpack_dir / ".l10n/cache").iterdir()},
            {"kept.json": '"FromArchive"', "repaired.json": '"RepairedPerFile"', "late.json": '"LatePerFile"'},
        )

        # Pack after mid-unpack cancellation: merges archive + per-file with per-file precedence.
        repack_dir = self.root / "coexist-repack"
        (repack_dir / ".l10n/cache").mkdir(parents=True)
        (repack_dir / ".l10n/cache/l10n-memory.tar").write_bytes(archive_bytes)
        (repack_dir / ".l10n/cache/repaired.json").write_text('"RepairedPerFile"')
        (repack_dir / ".l10n/cache/late.json").write_text('"LatePerFile"')
        self.command(repack_dir, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     pack_script, env=self.env)
        self.assertEqual([p.name for p in (repack_dir / ".l10n/cache").iterdir()], ["l10n-memory.tar"])
        self.command(repack_dir, "bash", "--noprofile", "--norc", "-eo", "pipefail", "-c",
                     unpack_script, env=self.env)
        self.assertEqual(
            {p.name: p.read_text() for p in (repack_dir / ".l10n/cache").iterdir()},
            {"kept.json": '"FromArchive"', "repaired.json": '"RepairedPerFile"', "late.json": '"LatePerFile"'},
        )


if __name__ == "__main__":
    unittest.main()
