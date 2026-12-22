"""Launch this host's share of the 40-process SQLite Runner experiment."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import time


def run_one(binary, directory, start_ns):
    env = dict(os.environ, TMPDIR=str(directory), TOKIO_WORKER_THREADS="2",
               CP_OFFER_MS="59000", CP_RUNNER_INFLIGHT="32", CP_RUNNER_ITEMS="25000")
    remaining = start_ns - time.time_ns()
    if remaining > 0:
        time.sleep(remaining / 1_000_000_000)
    launched = time.time_ns()
    child = subprocess.run([binary, "runner"], env=env, text=True, stdout=subprocess.PIPE,
                           check=False, timeout=180)
    # The probe emits a useful report even if it missed its deadline.
    report = json.loads(child.stdout)
    report["exit_code"] = child.returncode
    report["launched_ns"] = launched
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--processes", type=int, required=True)
    parser.add_argument("--start", type=int, help="shared future Unix timestamp in seconds")
    parser.add_argument("disks", type=Path, nargs="+", help="writable temporary directories")
    args = parser.parse_args()
    if not 1 <= args.processes <= 40:
        parser.error("expected 1 to 40 processes")
    binary = args.binary.resolve(strict=True)
    disks = [d.resolve(strict=True) for d in args.disks]
    if any(not d.is_dir() or not os.access(d, os.W_OK | os.X_OK) for d in disks):
        parser.error("each disk must be a writable directory")
    start_ns = (args.start * 1_000_000_000 if args.start is not None
                else time.time_ns() + 1_000_000_000)
    if start_ns <= time.time_ns():
        parser.error("shared start has already passed")

    with ThreadPoolExecutor(max_workers=args.processes) as workers:
        pending = [workers.submit(run_one, binary, disks[i % len(disks)], start_ns)
                   for i in range(1, args.processes + 1)]
        reports = [job.result() for job in pending]

    completed = sum(row["on_time_items"] for row in reports)
    planned = args.processes * 25_000
    ok = all(row["exit_code"] == 0 and row["scheduled_items"] == 25_000
             and row["window_target_met"] for row in reports) and completed == planned
    print(json.dumps({"target_start_ns": start_ns, "scheduled_items": planned,
                      "on_time_items": completed, "passed": ok, "processes": reports}))
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
