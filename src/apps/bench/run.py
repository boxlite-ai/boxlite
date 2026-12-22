"""Run one local process at a time. Never use application credentials or remote endpoints."""

import csv
from collections import Counter
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
SCENARIOS = ("http", "tower", "rpc", "rpc-double", "sql", "sql-batch", "pipeline", "lua")
RUN = Path(os.getenv("CP_RUN_DIR", ROOT / "target/cp-local")).resolve()


def command(*args):
    return subprocess.check_output(args, text=True, cwd=ROOT).strip()


def summarize(path, summary):
    with path.open() as raw:
        rows = list(csv.DictReader(raw))
    warm_errors = sum(r["status"] != "ok" for r in rows if r["phase"] == "warmup")
    rows = [r for r in rows if r["phase"] == "measure"]
    statuses = Counter(row["status"] for row in rows)
    count = summary["count"]
    unsent = count - len(rows)
    ok = statuses["ok"]
    summary.update(warmup_errors=warm_errors, unsent=unsent, unconfirmed=statuses["unknown"],
                   failed=statuses["error"], successful=ok, error_rate=(count - ok) / count,
                   batch_per_second=ok / summary["elapsed_s"],
                   items_per_second=ok * summary["batch"] / summary["elapsed_s"],
                   cpu_percent=100 * summary["cpu_s"] / summary["elapsed_s"])
    for field in ("queue_ns", "connection_wait_ns", "total_ns"):
        samples = sorted(int(row[field]) for row in rows)
        if samples:
            summary[field] = {f"p{p}": samples[math.ceil(p * len(samples) / 100) - 1]
                              for p in [50, 90, 95, 99]}
    return ok == count and not warm_errors


def memory():
    if platform.system() == "Darwin":
        return int(command("sysctl", "-n", "hw.memsize"))
    return os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")


def main():
    os.umask(0o077)
    name = json.loads((RUN / "active.json").read_text())["name"]
    if not re.fullmatch(r"boxlite-cp-[0-9a-f]{16}", name):
        sys.exit("Invalid local run")
    project = RUN / name
    endpoints = json.loads((project / "endpoints.json").read_text())
    destination = Path(os.getenv("CP_BENCH_DIR", Path(tempfile.gettempdir()) / f"cp-bench-{time.time_ns()}")).resolve()
    if destination.is_relative_to(ROOT):
        sys.exit("CP_BENCH_DIR must be outside the worktree")
    destination.mkdir(parents=True, exist_ok=False)
    print("Benchmark evidence:", destination, flush=True)
    spec = json.loads((project / "compose.json").read_text())
    provenance = {
        "head": command("git", "rev-parse", "HEAD"),
        "status": command("git", "status", "--short", "--", "src/apps", "Cargo.toml", "Cargo.lock"),
        "os": platform.platform(), "machine": platform.machine(), "logical_cpus": os.cpu_count(),
        "memory_bytes": memory(), "rustc": command("rustc", "--version"),
        "images": {name: service["image"] for name, service in spec["services"].items()},
        "docker_cpu_memory": command("docker", "info", "-f", "{{.NCPU}} {{.MemTotal}}"),
        "profile": "release", "cpu_affinity": "unrestricted, shared client/server process",
        "resource_scope": "process CPU during measurement and lifetime peak RSS. Excludes Docker services",
    }
    (destination / "machine.json").write_text(json.dumps(provenance, indent=2))
    shutil.copyfile(ROOT / "src/apps/Cargo.lock", destination / "Cargo.lock")
    env = {k: v for k, v in os.environ.items() if k in ("PATH", "CP_COUNT", "CP_CONCURRENCY", "CP_WARMUP")}
    env.update(CP_BENCH_DIR=str(destination), CP_DATABASE_URL=endpoints["CP_DATABASE_URL"],
               CP_VALKEY_URL=endpoints["CP_VALKEY_URL"])
    binary = Path(os.getenv("CARGO_TARGET_DIR", ROOT / "src/apps/target")) / "release/cp-bench"
    summaries = []
    failed = False
    for scenario in SCENARIOS:
        run = subprocess.run([binary, scenario], text=True, env=env, capture_output=True, cwd=ROOT, timeout=600)
        (destination / f"{scenario}.log").write_text(run.stderr)
        if run.returncode:
            print(f"{scenario} failed, see {scenario}.log", flush=True)
            failed = True
            continue
        summary = json.loads(run.stdout)
        if not summarize(destination / f"{scenario}.csv", summary):
            failed = True
        summaries.append(summary)
        print(json.dumps(summary), flush=True)
        (destination / "summary.json").write_text(json.dumps(summaries, indent=2))
    if failed:
        sys.exit("One or more baseline checks failed. See the raw samples")


if __name__ == "__main__":
    main()
