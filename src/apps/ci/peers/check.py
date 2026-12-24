"""Run the pinned and working-tree peers without checking out another revision."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


BASE = "5b03523f4734f711161711b2ef59b7e14b02d9c6"
ROOT = Path(__file__).resolve().parents[4]
CACHE = ROOT / "target/cp-peers"
# Keep the whole dependency graph for Cargo.lock, including other members' targets.
SOURCES = ["Cargo.lock", "Cargo.toml", ":(glob)**/Cargo.toml", ":(glob)**/*.rs"]
BASE_SOURCES = [*SOURCES, "apps/control-plane/runner/src/schema.sql"]
# Building the current peer also compiles both Runner modules and the local Runtime.
CURRENT_SOURCES = [
    *SOURCES,
    "src/apps/Cargo.lock",
    ":(glob)src/apps/runner/src/**/*.sql",
    "src/boxlite/download-archive.sh",
    "src/boxlite/src/agents/home.sh",
    "src/boxlite/src/kvm_smoke.c",
    "src/boxlite/resources/seccomp/",
    "src/boxlite/resources/seatbelt/",
    "src/shared/proto/",
]


def export_base(tree):
    env = dict(os.environ, GIT_NO_LAZY_FETCH="1", GIT_NO_REPLACE_OBJECTS="1")
    if subprocess.run(["git", "cat-file", "-e", BASE + "^{commit}"], cwd=ROOT, env=env).returncode:
        raise SystemExit(f"cp-peers needs local commit {BASE}. Use a full-history checkout.")
    with tempfile.TemporaryFile(dir=tree) as archive:
        subprocess.run(["git", "archive", "--format=tar", BASE, "--", *BASE_SOURCES],
                       cwd=ROOT, env=env, stdout=archive, check=True)
        archive.seek(0)
        subprocess.run(["tar", "-xf", "-"], cwd=tree, stdin=archive, check=True)


def export_current(tree):
    files = subprocess.check_output(
        ["git", "ls-files", "-coz", "--exclude-standard", "--", *CURRENT_SOURCES], cwd=ROOT)
    for name in files.split(b"\0"):
        source = ROOT / os.fsdecode(name)
        if source.is_file():
            dest = tree / source.relative_to(ROOT)
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, dest)


def build(work, current):
    version = "current" if current else BASE
    tree = work / version
    tree.mkdir()
    if current:
        export_current(tree)
    else:
        export_base(tree)

    name = "cp_peer_current" if current else "cp_peer_baseline"
    workspace = tree / "src/apps" if current else tree
    runner = workspace / "runner" if current else tree / "apps/control-plane/runner"
    bins = runner / "src/bin"
    bins.mkdir(exist_ok=True)
    shutil.copyfile(Path(__file__).with_name("peer.rs"), bins / f"{name}.rs")
    # Only the new client has the inventory API. Never edit either Cargo manifest.
    command = ["cargo", "rustc", "--locked", "-p", "cp-runner", "--bin", name,
               "--target-dir", CACHE / version, "--message-format=json-render-diagnostics",
               "--", "--check-cfg=cfg(cp_current)"]
    if current:
        command.append("--cfg=cp_current")
    print(f"Building {name} from {version}", flush=True)
    output = subprocess.check_output(command, cwd=workspace)
    for line in output.splitlines():
        record = json.loads(line)
        if (record["reason"] == "compiler-artifact" and record["target"]["name"] == name
                and record.get("executable")):
            return shutil.copy2(record["executable"], work / name)
    raise SystemExit(f"Cargo produced no executable for {name}")


def main():
    CACHE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=CACHE) as temp:
        work = Path(temp)
        old = build(work, False)
        new = build(work, True)
        for server, client in [(new, old), (old, new)]:
            print(f"{client.name} -> {server.name}", flush=True)
            subprocess.run([server, "serve", client], cwd=work, check=True, timeout=45)


if __name__ == "__main__":
    main()
