"""Restore a pending translation PR without replacing newer base-branch changes."""
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys
import tempfile


def git(*args, **kwargs):
    return subprocess.run(
        ["git", "--literal-pathspecs", *args], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        **kwargs,
    ).stdout


def safe_path(path):
    if (not isinstance(path, str) or not path or "\\" in path
            or "\n" in path or "\r" in path
            or PurePosixPath(path).is_absolute()
            or any(p in ("", ".", "..", ".git", ".struo") for p in path.split("/"))):
        raise ValueError("invalid pending translation path")
    return path


def lock_path(source, locale):
    return safe_path(f".10n/{safe_path(source)}/{locale}.lock")


def recover():
    branch = os.environ["L10N_BRANCH"]
    git("check-ref-format", "--branch", branch)
    base_branch = git("symbolic-ref", "--short", "HEAD").decode().strip()
    if branch == base_branch:
        raise ValueError("translation branch must differ from the base branch")
    prs = json.loads(subprocess.check_output([
        "gh", "pr", "list", "--repo", os.environ["GITHUB_REPOSITORY"],
        "--head", branch, "--base", base_branch, "--state", "open",
        "--json", "headRefOid,isCrossRepository",
    ]))
    prs = [pr for pr in prs if not pr["isCrossRepository"]]
    if not prs:
        return [], False
    if len(prs) != 1:
        raise ValueError("expected one pending translation PR")
    if subprocess.run(["git", "diff", "--cached", "--quiet"]).returncode:
        raise ValueError("pending-PR recovery requires an unstaged index")
    fetch = ["fetch", "--no-tags"]
    if git("rev-parse", "--is-shallow-repository").strip() == b"true":
        fetch.append("--unshallow")
    git(*fetch, "origin", f"refs/heads/{base_branch}",
        f"+refs/heads/{branch}:refs/l10n/pending")
    pending = git("rev-parse", "refs/l10n/pending").decode().strip()
    if pending != prs[0]["headRefOid"]:
        raise ValueError("pending PR changed during recovery; rerun the workflow")
    ancestor = git("merge-base", "HEAD", pending).decode().strip()
    changed = git("diff", "--name-only", "--no-renames", "-z", ancestor, pending)
    paths = [safe_path(p.decode()) for p in changed.split(b"\0") if p]
    if not paths:
        return [], False

    # The fork's config, not a pending PR's contents, defines generated paths.
    # Include old base locks too, so source retirement can restore deletions.
    with tempfile.TemporaryDirectory(prefix="l10n-recover-") as directory:
        checkout = str(Path(directory) / "base")
        git("worktree", "add", "--detach", checkout, ancestor)
        try:
            plan = json.loads(subprocess.check_output(["l10n", "-C", checkout, "plan"]))
            owned = {lock_path(p["source"], p["locale"]): p["output"] for p in plan}
            files = git("ls-tree", "-r", "-z", ancestor, "--", ".10n")
            for record in files.split(b"\0"):
                if not record:
                    continue
                metadata, name = record.split(b"\t", 1)
                name = name.decode()
                if not name.endswith(".lock"):
                    continue
                if metadata.split()[0] not in (b"100644", b"100755"):
                    raise ValueError("translation locks must be regular files")
                lock = json.loads(git("show", f"{ancestor}:{name}"))
                if name != lock_path(lock["source_path"], Path(name).stem):
                    raise ValueError("translation lock path mismatch")
                owned[name] = safe_path(lock["output_path"])
            current_plan = json.loads(subprocess.check_output(["l10n", "plan"]))
            current_sources = {p["source"] for p in current_plan}
            current_locks = {lock_path(p["source"], p["locale"]): p["output"] for p in current_plan}
            current_outputs = {output: name for name, output in current_locks.items()}
            for name, output in owned.items():
                if name not in paths and output not in paths:
                    continue
                if (output in current_sources
                        or current_outputs.get(output, name) != name
                        or current_locks.get(name, output) != output):
                    raise ValueError(f"current base changed translation ownership: {output}")
            allowed = set(owned) | set(owned.values())
            for path in paths:
                if path not in allowed:
                    raise ValueError(f"pending PR contains a non-translation path: {path}")
                for revision in (ancestor, pending):
                    entry = git("ls-tree", revision, "--", path)
                    if entry and entry.split()[0] not in (b"100644", b"100755"):
                        raise ValueError(f"pending PR contains a non-regular file: {path}")
                if path in owned and git("ls-tree", pending, "--", path):
                    lock = json.loads(git("show", f"{pending}:{path}"))
                    if (path != lock_path(lock["source_path"], Path(path).stem)
                            or lock["output_path"] != owned[path]):
                        raise ValueError(f"pending PR changed lock ownership: {path}")

            # Merge in an isolated index: conflicts leave the checkout untouched.
            env = dict(os.environ, GIT_INDEX_FILE=str(Path(directory) / "index"))
            git("read-tree", "HEAD", env=env)
            outstanding = [p for p in paths if git("ls-tree", "HEAD", "--", p)
                           != git("ls-tree", pending, "--", p)]
            if outstanding:
                patch = git("diff", "--binary", "--full-index", "--no-renames",
                            ancestor, pending, "--", *outstanding)
                git("apply", "--cached", "--3way", input=patch, env=env)
            tree = git("write-tree", env=env).decode().strip()
            # Restoring a previously absent output can make it match a new main
            # source glob. Validate the prospective tree before touching main.
            git("-C", checkout, "read-tree", "--reset", "-u", tree)
            prospective = json.loads(subprocess.check_output(["l10n", "-C", checkout, "plan"]))
            sources = {p["source"] for p in prospective}
            for name, output in owned.items():
                if (name in paths or output in paths) and output in sources:
                    raise ValueError(f"current base changed translation ownership: {output}")
            merged = git("diff", "--binary", "--full-index", "HEAD", tree)
            restored = [p.decode() for p in git(
                "diff", "--name-only", "--no-renames", "-z", "HEAD", tree,
            ).split(b"\0") if p]
            if merged:
                git("apply", "--index", "--check", input=merged)
                # Leave deletions tracked in the real index until the publisher's
                # git add; already-staged deletions would be unmatched pathspecs.
                git("apply", input=merged)
            # A pending retirement can already have removed the last lock. Avoid
            # calling translate on that completed batch, not on arbitrary empty plans.
            retired_all = (not current_plan and not any(Path(".10n").rglob("*.lock"))
                           and all(not Path(p).exists() for p in paths))
        finally:
            git("worktree", "remove", "--force", checkout)
    return restored, retired_all


if __name__ == "__main__":
    try:
        restored, retired_all = recover()
        Path(".l10n").mkdir(exist_ok=True)
        Path(".l10n/pending.json").write_text(json.dumps({
            "paths": restored, "retired_all": retired_all,
        }) + "\n")
        print(f"Recovered {len(restored)} pending translation paths")
    except (ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Pending-PR recovery failed: {error}", file=sys.stderr)
        if isinstance(error, subprocess.CalledProcessError) and error.stderr:
            print(error.stderr.decode(errors="replace"), file=sys.stderr)
        sys.exit(1)
