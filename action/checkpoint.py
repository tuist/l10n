#!/usr/bin/env python3
"""Persist validated file records on an append-only Git branch, not an evictable cache."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from recover import git


def fetch(branch):
    ref = f"refs/heads/{branch}"
    if not git("ls-remote", "origin", ref).strip():
        return None
    git("fetch", "--quiet", "--no-tags", "origin", f"+{ref}:refs/l10n/checkpoints")
    return git("rev-parse", "refs/l10n/checkpoints").decode().strip()


def validate(data):
    record = json.loads(data)
    if (not isinstance(record["output"], str)
            or hashlib.sha256(record["output"].encode()).hexdigest() != record["lock"]["output_hash"]
            or not isinstance(record["units"], dict)
            or any(not re.fullmatch(r"[0-9a-f]{64}", key) or not isinstance(value, str)
                   for key, value in record["units"].items())):
        raise ValueError("invalid validated file checkpoint")
    return record


def record_key(record):
    # Revalidating a restored file changes its timestamp/provenance, not its work.
    identity = [record["lock"]["hash"], record["lock"]["output_path"], record["output"], record["units"]]
    return hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()


def contains(head, path):
    if head and git("ls-tree", head, "--", path):
        if record_key(validate(git("show", f"{head}:{path}"))) != Path(path).stem:
            raise ValueError("checkpoint record digest mismatch")
        return True
    return False


def restore(head):
    if head is None:
        return
    directory = Path(".l10n/cache")
    if Path(".l10n").is_symlink() or directory.is_symlink():
        raise ValueError("translation cache must not be a symlink")
    directory.mkdir(parents=True, exist_ok=True)
    count = 0
    for entry in git("ls-tree", "-r", "-z", head).split(b"\0"):
        if not entry:
            continue
        metadata, path = entry.split(b"\t", 1)
        path = path.decode()
        if metadata.split()[0] != b"100644" or not re.fullmatch(r"records/[0-9a-f]{64}\.json", path):
            raise ValueError("checkpoint branch contains an unexpected path")
        data = git("show", f"{head}:{path}")
        record = validate(data)
        if record_key(record) != Path(path).stem:
            raise ValueError("checkpoint record digest mismatch")
        for key, value in record["units"].items():
            target = directory / f"{key}.json"
            if target.is_symlink():
                raise ValueError("translation cache entry must not be a symlink")
            if target.exists():
                continue
            with tempfile.NamedTemporaryFile(dir=directory, delete=False) as temporary:
                temporary.write(json.dumps(value).encode())
            os.replace(temporary.name, target)
        count += 1
    print(f"Restored {count} durable file checkpoints")


def publish(branch, data):
    path = f"records/{record_key(validate(data))}.json"
    restored = subprocess.run(["git", "rev-parse", "--verify", "refs/l10n/checkpoints"],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if restored.returncode == 0 and contains(restored.stdout.decode().strip(), path):
        return
    blob = git("hash-object", "-w", "--stdin", input=data).decode().strip()
    # A newer run may start while cancellation is finishing. Append to its tree
    # rather than replacing it; normal pushes reject races without rewriting history.
    for _ in range(5):
        head = fetch(branch)
        if contains(head, path):
            return
        with tempfile.TemporaryDirectory(prefix="l10n-checkpoint-") as directory:
            env = dict(os.environ, GIT_INDEX_FILE=str(Path(directory) / "index"),
                       GIT_AUTHOR_NAME="l10n[bot]", GIT_AUTHOR_EMAIL="l10n@users.noreply.github.com",
                       GIT_COMMITTER_NAME="l10n[bot]", GIT_COMMITTER_EMAIL="l10n@users.noreply.github.com")
            git("read-tree", head if head else "--empty", env=env)
            git("update-index", "--add", "--cacheinfo", f"100644,{blob},{path}", env=env)
            tree = git("write-tree", env=env).decode().strip()
            if head and tree == git("rev-parse", f"{head}^{{tree}}").decode().strip():
                return
            parents = ["-p", head] if head else []
            commit = git("commit-tree", tree, *parents, env=env,
                         input=b"chore(l10n): checkpoint validated translations\n").decode().strip()
            push = subprocess.run(["git", "push", "--quiet", "origin", f"{commit}:refs/heads/{branch}"],
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if push.returncode == 0:
                git("update-ref", "refs/l10n/checkpoints", commit)
                return
            # Retry only a concurrent append, not authentication or server errors.
            if fetch(branch) == head:
                raise ValueError("cannot publish translation checkpoint; check repository write access")
    raise ValueError("checkpoint branch kept changing; retry the translation run")


if __name__ == "__main__":
    try:
        # Honor the action's token without putting it in Git arguments or config files.
        if os.environ.get("GH_TOKEN"):
            count = int(os.environ.get("GIT_CONFIG_COUNT", "0"))
            key = f"http.{os.environ.get('GITHUB_SERVER_URL', 'https://github.com')}/.extraheader"
            auth = base64.b64encode(f"x-access-token:{os.environ['GH_TOKEN']}".encode()).decode()
            os.environ.update({
                "GIT_CONFIG_COUNT": str(count + 2),
                f"GIT_CONFIG_KEY_{count}": key, f"GIT_CONFIG_VALUE_{count}": "",
                f"GIT_CONFIG_KEY_{count + 1}": key,
                f"GIT_CONFIG_VALUE_{count + 1}": f"AUTHORIZATION: basic {auth}",
            })
        branch = os.environ["L10N_BRANCH"] + "-checkpoints"
        git("check-ref-format", "--branch", branch)
        if branch == git("symbolic-ref", "--short", "HEAD").decode().strip():
            raise ValueError("checkpoint branch must differ from the base branch")
        if sys.argv[1:] == ["restore"]:
            restore(fetch(branch))
        elif not sys.argv[1:]:
            publish(branch, sys.stdin.buffer.read())
        else:
            raise ValueError("expected restore or a file checkpoint on stdin")
    except (ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        print(f"Translation checkpoint failed: {error}", file=sys.stderr)
        sys.exit(1)
