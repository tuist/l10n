"""Exercise pending-PR recovery with real Git remotes and the built l10n CLI."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import unittest


REPO = Path(__file__).resolve().parents[1]
RECOVERY = REPO / "action/recover.py"
BINARY = Path(os.environ.get("L10N_BINARY", REPO / ".struo/out/l10n/l10n")).resolve()


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.calls = []
        calls = self.calls

        class Provider(BaseHTTPRequestHandler):
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                units = json.loads(request["messages"][1]["content"])
                calls.append(units)
                output = [s.replace("Hello", "Hallo").replace("Welcome", "Willkommen") for s in units]
                body = json.dumps({"choices": [{"finish_reason": "stop", "message": {
                    "content": json.dumps(output),
                }}]}).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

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
        return self.command(checkout, "python3", str(RECOVERY), check=check)

    def translate(self, checkout, credentials=False, check=True):
        env = dict(self.env)
        if credentials:
            env["L10N_API_KEY"] = "fixture-not-a-secret"
        return self.command(checkout, "l10n", "translate", env=env, check=check)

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
                    self.assertNotEqual(result.returncode, 0)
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


if __name__ == "__main__":
    unittest.main()
