"""Require one measured result per API and implementation from each Make target."""

import os
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

# Keep coverage separate from exceptions. A fix deletes only its KNOWN entry.
REQUIRED = {
    "native": "remove.native reuse.native overwrite.native symlink.keep symlink.follow",
    "rest": "remove.rest reuse.rest overwrite.rest recursive.rest attach.rest symlink.path symlink.stream clone.rest",
    "serve": "remove.serve",
    "cloud": "remove.cloud-omitted remove.cloud-false remove.cloud-true",
    "node": "udp.node mount.node disk.node",
    "wrappers": (
        "stdin.python stdin.python-sync stdin.node wait.python wait.python-sync wait.node "
        "chunks.python chunks.python-sync chunks.node"
    ),
    "c": "stdin.c chunks.c memory.c disk.c",
    "go": "stdin.go-cmd-exec stdin.go-exec stdin.go-run memory.go disk.go name.go",
}

# One entry per observable discrepancy. The adapter must assert the exact effect
# before printing a token. A nonzero process exit can never match this list.
KNOWN = {
    "remove.serve": "forced",
    "remove.cloud-omitted": "destroyed",
    "remove.cloud-false": "destroyed",
    "overwrite.rest": "replaced",
    "reuse.rest": "adopted",
    "recursive.rest": "uploaded",
    "stdin.node": "open",
    "stdin.go-exec": "no-eof",
    "stdin.go-run": "no-eof",
    "stdin.c": "no-eof",
    "wait.python": "minus-one",
    "wait.python-sync": "minus-one",
    "attach.rest": "already-exists",
    "chunks.c": "inserted-newlines",
    "udp.node": "tcp",
    "mount.node": "managed",
    "disk.node": "truncated",
    "memory.go": "omitted",
    "disk.go": "omitted",
    "memory.c": "omitted",
    "disk.c": "omitted",
    "symlink.path": "omitted",
    "symlink.stream": "omitted",
    "clone.rest": "posted-first",
    "name.go": "empty",
}


def evaluate(suite, process, strict):
    required = REQUIRED[suite].split()
    observed = defaultdict(list)
    for line in process.stdout.splitlines():
        if line.startswith("CONFORMANCE "):
            fields = line.split()
            if len(fields) != 3 or fields[1] not in required:
                yield "FAIL", suite, "unknown or malformed observation"
                continue
            observed[fields[1]].append(fields[2])

    if process.returncode:
        yield "FAIL", suite, f"process exited {process.returncode}"
    for key in required:
        actual = observed[key]
        if not actual:
            yield "FAIL", key, "missing observation"
        elif len(actual) != 1:
            yield "FAIL", key, "duplicate observation"
        elif key in KNOWN and actual == ["pass"]:
            yield "XPASS", key, "remove the resolved exception"
        elif actual != [KNOWN.get(key, "pass")]:
            yield "FAIL", key, f"expected {KNOWN.get(key, 'pass')}, see test output"
        elif key in KNOWN:
            yield "FAIL" if strict else "XFAIL", key, KNOWN[key]
        else:
            yield "PASS", key, ""


def run(suite):
    print(f"Running API conformance ({suite})", flush=True)
    return subprocess.run(
        ["make", f"test:api-conformance:{suite}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=1200,
    )


def main():
    keys = [key for group in REQUIRED.values() for key in group.split()]
    if not keys or len(keys) != len(set(keys)) or KNOWN.keys() - set(keys):
        sys.exit("Invalid API conformance inventory")
    strict = os.environ.get("CONFORMANCE_STRICT") == "1"
    results = []
    for suite in REQUIRED:
        try:
            process = run(suite)
        except subprocess.TimeoutExpired:
            results.append(("FAIL", suite, "timed out"))
            continue
        rows = list(evaluate(suite, process, strict))
        if any(status in ("FAIL", "XPASS") for status, _, _ in rows):
            print(process.stdout)
        results.extend(rows)

    report = ["## API conformance", "", "| Result | Check | Detail |", "| --- | --- | --- |"]
    report.extend(f"| {status} | {key} | {detail} |" for status, key, detail in results)
    print("\n".join(report))
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with Path(path).open("a", encoding="utf-8") as summary:
            print("\n".join(report), file=summary)
    return int(any(status in ("FAIL", "XPASS") for status, _, _ in results))


if __name__ == "__main__":
    sys.exit(main())
