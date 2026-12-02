"""Exercise the action installer offline, including checksum rejection."""
import hashlib
import io
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

INSTALLER = Path(__file__).resolve().parents[1] / "action/install.sh"


class InstallTest(unittest.TestCase):
    def install(self, runner_os="Linux", runner_arch="X64", corrupt=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixtures = root / "releases"
            fixtures.mkdir()
            target = "x86_64-unknown-linux-gnu"
            for name in ("l10n", "struo"):
                archive = fixtures / f"{name}-1.0.0-{target}.tar.gz"
                with tarfile.open(archive, "w:gz") as tar:
                    data = f"#!/bin/sh\necho '{name} 1.0.0'\n".encode()
                    info = tarfile.TarInfo(name)
                    info.size = len(data)
                    info.mode = 0o755
                    tar.addfile(info, io.BytesIO(data))
                checksum = "0" * 64 if corrupt else hashlib.sha256(archive.read_bytes()).hexdigest()
                archive.with_suffix(".gz.sha256").write_text(f"{checksum}  {archive.name}\n")
            bin_dir = root / "bin"
            bin_dir.mkdir()
            gh = bin_dir / "gh"
            gh.write_text("""#!/usr/bin/env bash
set -euo pipefail
[[ "$1 $2" == 'release download' ]]
shift 3
patterns=()
while (($#)); do
  case "$1" in
    --repo) shift 2 ;;
    --pattern) patterns+=("$2"); shift 2 ;;
    --dir) destination="$2"; shift 2 ;;
    *) exit 8 ;;
  esac
done
for pattern in "${patterns[@]}"; do cp "$RELEASE_FIXTURES/$pattern" "$destination/"; done
""")
            gh.chmod(0o755)
            path_file = root / "github-path"
            result = subprocess.run(["bash", str(INSTALLER)], env={
                **os.environ,
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "RUNNER_OS": runner_os, "RUNNER_ARCH": runner_arch,
                "RUNNER_TEMP": str(root), "GITHUB_PATH": str(path_file),
                "L10N_INSTALL_VERSION": "1.0.0", "STRUO_INSTALL_VERSION": "1.0.0",
                "L10N_USE_CACHE": "true", "RELEASE_FIXTURES": str(fixtures),
            }, capture_output=True, text=True)
            if result.returncode == 0:
                installed = Path(path_file.read_text().strip())
                self.assertEqual(subprocess.check_output([str(installed / "l10n"), "--version"], text=True).strip(), "l10n 1.0.0")
                self.assertTrue((installed / "struo").is_file())
            else:
                self.assertFalse(path_file.exists())
            return result

    def test_installs_verified_release_binaries(self):
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_checksum_mismatch(self):
        result = self.install(corrupt=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum mismatch", result.stderr)

    def test_rejects_unsupported_platform(self):
        result = self.install(runner_os="Windows")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("supports Linux and macOS", result.stderr)


if __name__ == "__main__":
    unittest.main()
