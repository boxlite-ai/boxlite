"""Local worktree hooks and CI. Never include matches or paths in diagnostics."""
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

BRANCH = "refs/heads/milion-boxes"
ACCOUNT = re.compile(rb"(?i)[\w.-]+@(?!example-)[a-z][\w-]{5,29}\.iam\.gserviceaccount\.com")


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.PIPE)


@lru_cache
def private_values():
    values = [os.getenv("CP_ULTRA_PROJECT", ""), os.getenv("CP_GCP_PROJECT", "")]
    path = Path.home() / ".boxlite-cpctrl/operator.json"
    if path.exists():
        values.append(json.loads(path.read_bytes())["project"])
    return [v.lower().encode() for v in values if v and not v.startswith("example-")]


def inspect(data):
    if ACCOUNT.search(data) or any(v in data.lower() for v in private_values()):
        raise ValueError("private project or account")


def scan(*args, data=None):
    # Never let a checkout disable the scanner with an inline comment or ignore file.
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory) / "rules.toml"
        config.write_text("[extend]\nuseDefault = true\n")
        subprocess.run(["gitleaks", *args, "--no-banner", "--redact=100", "--ignore-gitleaks-allow",
                        "--gitleaks-ignore-path", directory, "--config", config, "--max-archive-depth=3"],
                       input=data, capture_output=True, check=True, timeout=300)


def patch(data):
    inspect(b"\n".join(line for line in data.splitlines() if line.startswith((b"+", b"diff --git"))))


def staged(message):
    for role in ("AUTHOR", "COMMITTER"):
        inspect(git("var", f"GIT_{role}_IDENT"))
    inspect(message)
    scan("stdin", data=message)
    patch(git("diff", "--cached", "--no-ext-diff", "--no-textconv", "-U0"))
    scan("git", "--staged")


def is_commit_id(value):
    return isinstance(value, str) and value != "0" * 40 and re.fullmatch("[0-9a-f]{40}", value) is not None


def history(base, head, *, pr_merge=None):
    if not all(is_commit_id(x) for x in (base, head)):
        raise ValueError("invalid commit range")
    # GitHub may refresh the merge ref after the event's base SHA was recorded.
    # Validate the base side of the merge, but scan from the original base.
    git("merge-base", "--is-ancestor", base, head + "^1" if head == pr_merge else head)
    revs = base + ".." + head
    messages = []
    for commit in git("rev-list", revs).splitlines():
        fields = git("show", "-s", "--format=%an <%ae>%n%cn <%ce>%x00%B", commit)
        identities, message = fields.split(b"\0", 1)
        inspect(identities)
        inspect(message)
        messages.append(message)
        patch(git("show", "-m", "--format=", "--no-ext-diff", "--no-textconv", "-U0", commit))
    if messages:
        scan("stdin", data=b"\n".join(messages))
        scan("git", "--log-opts=-m --full-history " + revs)
    print("Verified commits:", len(messages))


def artifact(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError("regular artifact required")
    data = path.read_bytes()
    inspect(data)
    if path.name.endswith(".tar.gz"):
        import tarfile
        with tarfile.open(path) as archive:
            for item in archive:
                if not item.isfile():
                    raise ValueError("unexpected archive entry")
                inspect(item.name.encode())
                inspect(archive.extractfile(item).read())
    scan("dir", str(path))


def install():
    hooks = Path(git("config", "--worktree", "--get", "core.hooksPath").decode().strip())
    directory = Path(git("rev-parse", "--absolute-git-dir").decode().strip()).resolve()
    if (not hooks.resolve().is_relative_to(directory) or hooks.resolve() != hooks
            or not hooks.is_dir() or git("symbolic-ref", "HEAD").decode().strip() != BRANCH):
        raise ValueError("dedicated worktree hooks required")
    for name in ("commit-msg", "pre-push"):
        path = hooks / name
        body = f'#!/bin/sh\nexec python3 -IB src/apps/ci/privacy.py {name} "$@"\n'
        if path.is_symlink() or (path.exists() and path.read_text() != body):
            raise ValueError("existing hook cannot be replaced")
        if not path.exists():
            with path.open("x") as handle:
                handle.write(body)
        path.chmod(0o700)


def main(args):
    mode, *values = args
    if mode == "install":
        install()
    elif mode == "commit-msg":
        staged(Path(values[0]).read_bytes())
    elif mode == "staged":
        staged(b"")
    elif mode == "pre-push":
        for line in sys.stdin:
            _, head, ref, base = line.split()
            if ref == BRANCH:
                history(base, head)
    elif mode == "ci":
        pr_merge = None
        if (os.getenv("GITHUB_EVENT_NAME") == "pull_request" and
                re.fullmatch(r"refs/pull/[1-9][0-9]*/merge", os.getenv("GITHUB_REF", ""))):
            pr_merge = os.getenv("GITHUB_SHA")
        history(os.environ["CP_BASE_SHA"], git("rev-parse", "HEAD").decode().strip(), pr_merge=pr_merge)
    elif mode == "artifact" and values:
        for path in values:
            artifact(Path(path))
    else:
        raise ValueError("unknown check")


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Exception as error:
        reason = "scan failed or findings detected" if isinstance(error, subprocess.SubprocessError) else type(error).__name__
        sys.exit(f"Privacy gate blocked ({reason}). Check the commit range, private projects, service accounts and Gitleaks results.")
