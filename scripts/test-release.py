#!/usr/bin/env python3
"""Regression checks for release selection, without network access or publishing."""

import hashlib
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


REPO = pathlib.Path(__file__).resolve().parent.parent


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        shutil.copytree(REPO / "scripts/release", self.root / "scripts/release")
        shutil.copy(REPO / "cliff.toml", self.root)
        self.tools = self.root / "tools"
        self.tools.mkdir()
        # Resolve the pinned binary before entering fixtures without mise config.
        # PATH may contain a shim, which recurses through our offline wrapper.
        cliff = subprocess.check_output(
            ["mise", "which", "git-cliff"], cwd=REPO, text=True,
        ).strip()
        self.wrapper = self.tools / "git-cliff"
        self.wrapper.write_text(f'#!/usr/bin/env bash\nexec "{cliff}" --offline "$@"\n')
        self.wrapper.chmod(0o755)
        self.env = dict(os.environ, PATH=str(self.tools) + os.pathsep + os.environ["PATH"])
        # Test output must never leak into the surrounding Actions job outputs.
        self.env.pop("GITHUB_OUTPUT", None)
        self.run_command("git", "init", "--quiet")
        self.run_command("git", "config", "user.name", "Release Test")
        self.run_command("git", "config", "user.email", "release-test@example.invalid")

    def run_command(self, *args, check=True):
        result = subprocess.run(args, cwd=self.root, env=self.env,
                                text=True, capture_output=True)
        if check and result.returncode:
            self.fail(f"{args!r} exited {result.returncode}:\n{result.stdout}\n{result.stderr}")
        return result

    def commit(self, message):
        self.run_command("git", "commit", "--quiet", "--allow-empty", "-m", message)

    def detect(self):
        output = self.run_command("bash", "scripts/release/detect.sh").stdout
        return dict(line.split("=", 1) for line in output.splitlines())

    def test_initial_release_and_notes(self):
        # Git prepends its exec path, which can select a mise shim instead of
        # the configured git-cliff binary on PATH in a temporary repository.
        git_exec = self.root / "git-exec"
        git_exec.mkdir()
        shim = git_exec / "git-cliff"
        shim.write_text("#!/usr/bin/env bash\necho 'unconfigured git-cliff shim' >&2\nexit 17\n")
        shim.chmod(0o755)
        self.env["GIT_EXEC_PATH"] = str(git_exec)
        self.commit("feat: translate repositories")
        result = self.detect()
        self.assertEqual(result["should-release"], "true")
        self.assertEqual(result["next-version"], "0.1.0")
        notes = self.run_command("bash", "scripts/release/notes.sh", "--version", "0.1.0").stdout
        self.assertIn("translate repositories", notes)
        self.assertNotIn("## What's Changed", notes)

    def test_no_release_for_maintenance(self):
        self.commit("chore: initial setup")
        self.assertEqual(self.detect()["should-release"], "false")
        self.run_command("git", "tag", "0.1.0")
        self.commit("ci: improve checks")
        self.assertEqual(self.detect()["should-release"], "false")

    def test_fix_bump_uses_newest_semver_tag(self):
        self.commit("feat: initial translation")
        self.run_command("git", "tag", "0.9.0")
        self.commit("feat: add locale overlays")
        self.run_command("git", "tag", "0.10.0")
        self.commit("fix: preserve whitespace")
        result = self.detect()
        self.assertEqual(result["latest-version"], "0.10.0")
        self.assertEqual(result["next-version"], "0.10.1")
        notes = self.run_command("bash", "scripts/release/notes.sh", "--version", "0.10.1").stdout
        self.assertIn("compare/0.10.0...0.10.1", notes)
        self.assertNotIn("add locale overlays", notes)
        self.run_command("git", "tag", "0.10.1")
        self.assertEqual(self.detect()["should-release"], "false")

    def test_git_cliff_failure_is_not_no_release(self):
        self.commit("feat: initial translation")
        self.wrapper.write_text("#!/usr/bin/env bash\nexit 17\n")
        result = self.run_command("bash", "scripts/release/detect.sh", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("should-release=false", result.stdout)

    def test_cache_selection_checks_auth_and_remote_access(self):
        shutil.copy(REPO / "scripts/select-cache.sh", self.root / "scripts")
        fake_struo = self.tools / "struo"
        fake_struo.write_text(
            '#!/usr/bin/env bash\n'
            'if [[ "$1" == auth ]]; then exit "${AUTH_EXIT:-0}"; fi\n'
            '[[ "$STRUO_CACHE_PROVIDER" == tuist ]] || exit 99\n'
            'exit "${CACHE_EXIT:-0}"\n'
        )
        fake_struo.chmod(0o755)
        output_file = self.root / "github-env"
        self.env["GITHUB_ENV"] = str(output_file)
        for auth, cache, expected in [(0, 0, "tuist"), (1, 0, "local"), (0, 1, "local")]:
            with self.subTest(auth=auth, cache=cache):
                self.env.update(AUTH_EXIT=str(auth), CACHE_EXIT=str(cache))
                output_file.write_text("")
                result = self.run_command("bash", "scripts/select-cache.sh")
                self.assertIn(f"STRUO_CACHE_PROVIDER={expected}", result.stdout)
                self.assertEqual(output_file.read_text(), f"STRUO_CACHE_PROVIDER={expected}\n")

    @unittest.skipUnless(sys.platform == "linux", "GNU symbol/version tools are Linux-only")
    def test_archive_checksum_and_glibc_guard(self):
        # Isolate archive mechanics from compilation: supply a fixture binary
        # and a controlled symbol table, not a claim about its actual ABI.
        build = self.root / "scripts/build.sh"
        build.write_text("#!/usr/bin/env bash\nexit 0\n")
        build.chmod(0o755)
        binary = self.root / ".struo/out/l10n/l10n"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"fixture executable\n")
        binary.chmod(0o755)
        for notice in ("LICENSE", "NOTICE", "LICENSE-APACHE"):
            shutil.copy(REPO / notice, self.root)
        objdump = self.tools / "objdump"
        objdump.write_text("#!/usr/bin/env bash\necho GLIBC_2.35\n")
        objdump.chmod(0o755)
        args = ("bash", "scripts/release/package.sh", "--target",
                "x86_64-unknown-linux-gnu", "--version", "0.1.0")
        self.run_command(*args)
        archive = self.root / "dist/l10n-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
        with tarfile.open(archive) as packaged:
            self.assertEqual(set(packaged.getnames()), {"l10n", "LICENSE", "NOTICE", "LICENSE-APACHE"})
            self.assertEqual(packaged.extractfile("l10n").read(), binary.read_bytes())
            self.assertTrue(packaged.getmember("l10n").mode & 0o111)
        checksum = pathlib.Path(str(archive) + ".sha256").read_text().split()[0]
        self.assertEqual(checksum, hashlib.sha256(archive.read_bytes()).hexdigest())
        archive.unlink()
        objdump.write_text("#!/usr/bin/env bash\necho GLIBC_2.39\n")
        result = self.run_command(*args, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("above release baseline 2.35", result.stderr)
        self.assertFalse(archive.exists())

    def test_publish_rejects_missing_assets_without_calling_github(self):
        self.commit("feat: initial translation")
        (self.root / "notes.md").write_text("Release notes\n")
        (self.root / "dist").mkdir()
        fake_gh = self.tools / "gh"
        fake_gh.write_text("#!/usr/bin/env bash\ntouch github-was-called\nexit 99\n")
        fake_gh.chmod(0o755)
        result = self.run_command(
            "bash", "scripts/release/publish.sh", "--version", "0.1.0",
            "--notes", "notes.md", "--dist", "dist", check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing release assets", result.stderr)
        self.assertFalse((self.root / "github-was-called").exists())


if __name__ == "__main__":
    unittest.main()
