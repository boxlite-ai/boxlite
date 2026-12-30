"""Local release progress. A waiting reader never holds a lock or invokes a writer."""
from contextlib import contextmanager
from contextvars import ContextVar
import fcntl
import os
import subprocess
import sys
import threading
import time


PULSE_SECONDS = 10
_checkpoint = ContextVar("release_checkpoint", default=None)
LABELS = {
    "host": "Checking personal login and management access",
    "inspect": "Checking the target and stable version",
    "prepare": "Preparing the candidate",
    "source": "Checking Git source ancestry",
    "inputs": "Fetching and verifying CI inputs",
    "preflight": "Checking the component and destinations",
    "confirm-upload": "Waiting for upload approval",
    "publish": "Publishing the candidate",
    "readback": "Reconciling the original candidate",
    "plan": "Planning the change",
    "planned": "Plan ready",
    "confirm-apply": "Waiting for apply approval",
    "confirm-resume": "Waiting for resume approval",
    "apply": "Waiting for the management apply receipt",
    "observe": "Inspecting the original receipt",
    "resume": "Waiting for the management recovery receipt",
}


def display(stage, seconds, detail=""):
    # Only static labels and durations belong on stderr. Do not render argv,
    # exception bodies, receipt payloads or arbitrary fields from old records.
    try:
        print(f"[cpctrl {seconds:.1f}s] {LABELS.get(stage, 'Release')}{detail}", file=sys.stderr, flush=True)
    except (OSError, ValueError):
        pass  # A broken monitor must never affect a submission.


def checkpoint(name):
    update = _checkpoint.get()
    if update:
        update(name)


@contextmanager
def reporting(stage, save=None):
    start = time.monotonic()
    stopped = threading.Event()
    step = stage

    def update(name):
        nonlocal step
        if save:
            save(step=name)
        step = name
        display(step, time.monotonic() - start)

    def pulse():
        while not stopped.wait(PULSE_SECONDS):
            display(step, time.monotonic() - start, " (waiting)")

    display(stage, 0)
    thread = threading.Thread(target=pulse, daemon=True)
    thread.start()
    token = _checkpoint.set(update)
    try:
        yield
    finally:
        _checkpoint.reset(token)
        stopped.set()
        thread.join()
        display(stage, time.monotonic() - start, " (elapsed)")


def snapshot(directory, read):
    """Read the atomically replaced request, even while its writer is busy."""
    path = directory / "core.lock"
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            busy = True
        else:
            busy = False
        record = read()
        if not os.path.samestat(os.fstat(lock.fileno()), path.lstat()):
            raise RuntimeError("request lock changed")
        return record, busy


def follow(directory, read, watch):
    last = None
    while True:
        record, busy = snapshot(directory, read)
        if not busy:
            return record, False
        elapsed = max(0, time.time_ns() - record.get("stage_started_ns", time.time_ns())) // 1000
        if not watch:
            return dict(record, active_stage_us=elapsed), True
        step = record.get("step", record["stage"])
        current = (step, elapsed // (PULSE_SECONDS * 1_000_000))
        if current != last:
            display(step, elapsed / 1_000_000)
            last = current
        time.sleep(1)


def diagnosis(exc):
    """Classify selected conditions without forwarding third-party diagnostics."""
    if isinstance(exc, (TimeoutError, subprocess.TimeoutExpired)):
        return "TIMEOUT"
    if isinstance(exc, FileNotFoundError):
        return "DEPENDENCY_OR_FILE_MISSING"
    if isinstance(exc, PermissionError):
        return "PERMISSION_DENIED"
    if isinstance(exc, subprocess.CalledProcessError):
        err = str(exc.stderr or "").lower()
        if "rate limit" in err:
            return "RATE_LIMITED"
        if "host key verification failed" in err:
            return "HOST_KEY_MISMATCH"
        if "permission denied" in err or "forbidden" in err:
            return "PERMISSION_DENIED"
        if "login" in err or "reauth" in err:
            return "LOGIN_REQUIRED"
        if exc.returncode == 255:
            return "TRANSPORT_FAILED"
        return "SUBPROCESS_FAILED"
    if isinstance(exc, ValueError):
        if str(exc).startswith(("No local OS Login key", "OS Login key must")):
            return "LOCAL_KEY_REQUIRED"
        if str(exc).startswith(("Management host key mismatch", "Local SSH pin has changed")):
            return "HOST_KEY_MISMATCH"
        if str(exc).startswith(("a personal gcloud login", "select the ultra project", "Cannot resolve a single")):
            return "LOGIN_REQUIRED"
        if str(exc).startswith("unverified management tool"):
            return "TOOL_MISMATCH"
        return "VERIFICATION_FAILED"
    return "OPERATION_FAILED"
