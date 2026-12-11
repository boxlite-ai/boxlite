"""Shared support for the error-code cases, ``test_error_codes_*.py``.

A case is named for the row it proves: ``test_error_code_R###_<cause>``. The
number is the row's position in the error-code plan's manifest, counted from 1
in table order: start R001-R019, resume R020-R055, exec R056-R083, attach
R084-R114, create R115-R143, stop R144-R151, delete R152-R157 and the common
layer R158-R183.

Each case drives the real chain with raw HTTP or a WebSocket upgrade and
asserts the status, the exact ``code`` and the headers at the client boundary.
A fault comes from ``lib/faults.py`` and cannot outlive its case: the autouse
fixture proves the stack is healthy again.
"""

from __future__ import annotations

import contextlib
import http.client
import secrets
import threading

import faults
from conftest import DEFAULT_IMAGE, with_bounded_lifetime
from e2e_auth import ApiResponse, auth_context, request_full

# The API answers a synchronous wait that outlives its window after 30 seconds.
SYNC_WAIT_SECONDS = 30
DEFAULT_TIMEOUT = SYNC_WAIT_SECONDS + 60


def expect(reply: ApiResponse, status: int, code: str | None = None) -> ApiResponse:
    """Assert the status, the exact ``code`` and the JSON content type of an answer."""
    assert reply.status == status, f"expected HTTP {status}, got {reply}"
    if code is not None:
        assert reply.code == code, f"expected code {code!r}, got {reply}"
        assert reply.headers.get("content-type", "").startswith("application/json"), (
            f"expected JSON, got {reply.headers}")
    return reply


def expect_outage(reply: ApiResponse, code: str) -> ApiResponse:
    """Assert a temporary dependency failure: 503, its code and a positive Retry-After."""
    expect(reply, 503, code)
    assert reply.retry_after and reply.retry_after.isdigit(), f"missing Retry-After, got {reply.headers}"
    return reply


def require_local_stack() -> None:
    faults.require_local_stack()



# ─── Lifecycle requests ───────────────────────────────────────────────────────


def call(method: str, path: str, **options) -> ApiResponse:
    """Send one request to the Box API and return the answer, error statuses included."""
    return request_full(method, auth_context().v1(path), timeout=DEFAULT_TIMEOUT, **options)


def start(box_id: str, **options) -> ApiResponse:
    return call("POST", f"boxes/{box_id}/start", **options)


def stop(box_id: str, **options) -> ApiResponse:
    return call("POST", f"boxes/{box_id}/stop", **options)


def delete(box_id: str, **options) -> ApiResponse:
    return call("DELETE", f"boxes/{box_id}", **options)


def failed_box(box_id: str, **columns):
    """Make a Box one that failed, with ``columns`` recorded as its cause."""
    return faults.rows_changed("box", f"id = '{box_id}'", state="error", **columns)


def hold(job) -> None:
    """A stub script that claims a job and never reports it."""


def hold_starts(job):
    """A stub script that holds starts and completes every other job."""
    if job["type"] != "START_BOX":
        return faults.Complete()


def send_and_wait(request, *args):
    """Send a request that waits for its window; return the thread and the list receiving its answer."""
    answers: list = []

    def run() -> None:
        try:
            answers.append(request(*args))
        except (OSError, ValueError, http.client.HTTPException) as error:
            answers.append(error)

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread, answers


def answer_of(thread, answers):
    """Wait for the answer of a request sent through ``send_and_wait``."""
    thread.join(DEFAULT_TIMEOUT)
    assert answers, "the waiting request did not answer"
    return answers[0]


def hold_stops(job):
    """A stub script that holds stops and completes every other job."""
    if job["type"] != "STOP_BOX":
        return faults.Complete()


def deletion_failed(stub, box_id: str) -> None:
    """Delete ``box_id`` through a stub whose jobs fail, until the Box is one whose deletion failed."""
    expect(delete(box_id), 204)
    stub.wait_job("DESTROY_BOX", box_id)
    assert wait_state(box_id, "error", timeout=60) == "error"



@contextlib.contextmanager
def suspended_organization(organization_id: str):
    """Suspend the organization through the admin API until the block ends."""
    admin = auth_context().url_for
    # Both are bare POST routes: they answer 201 with no body, where their contract declares 204.
    expect(request_full("POST", admin(f"organizations/{organization_id}/suspend"), timeout=30), 201)
    try:
        yield
    finally:
        expect(request_full("POST", admin(f"organizations/{organization_id}/unsuspend"), timeout=30), 201)


@contextlib.contextmanager
def cloned_box(box_id: str, clone_id: str, **columns):
    """A second Box row: ``clone_id``, a name of its own, the other columns of ``box_id`` and ``columns``.

    The clone is gone once the block ends.
    """
    changed = {"id": clone_id, "name": "e2e clone " + secrets.token_hex(4), **columns}
    names = [name for name in faults.column_types("box") if name not in changed]
    quoted = [f'"{name}"' for name in changed] + [f'"{name}"' for name in names]
    copied = [faults._literal(value) for value in changed.values()] + quoted[len(changed):]
    faults.psql(
        f"insert into box ({', '.join(quoted)}) "
        f"select {', '.join(copied)} from box where id = {faults._literal(box_id)}")
    faults.drop_lookups("box")
    try:
        yield
    finally:
        faults.psql(f"delete from box where id = {faults._literal(clone_id)}")
        faults.drop_lookups("box")


# ─── Boxes ────────────────────────────────────────────────────────────────────

_created: set[str] = set()


@contextlib.contextmanager
def restored_stack():
    """Around one case: what an error-code case needs before and after.

    Before, Boxes a killed session left with a stub Runner go back to it.
    After, the Boxes the case created are removed and, if it used a fault, no
    fault is still active, no Box is left with a stub Runner, and the processes
    that ran the case's Boxes have exited.
    """
    if not faults.STATE.is_dir():
        yield
        return
    faults.recover_handed_boxes()
    running = len(faults.box_processes())
    faults.used = False
    created = set(_created)
    yield
    for box_id in list(_created - created):
        force_remove(box_id)
        _created.discard(box_id)
    if faults.used:
        faults.assert_stack_healthy()
        faults.wait_until(lambda: len(faults.box_processes()) <= running, "the Boxes' processes exiting", 120)


def named(**spec) -> dict:
    """The create body of a Box the suite can name and reclaim, without sending it."""
    return with_bounded_lifetime({"image": DEFAULT_IMAGE, "cpus": 1, "memory_mib": 256, "disk_size_gb": 4, **spec})


def create_box(**spec) -> ApiResponse:
    """POST a Box with the suite's bounded lifetime and the public image."""
    reply = request_full("POST", auth_context().v1("boxes"), body=named(**spec), timeout=DEFAULT_TIMEOUT)
    if isinstance(reply.body, dict) and isinstance(reply.body.get("box_id"), str):
        _created.add(reply.body["box_id"])
    return reply


def box_state(box_id: str) -> str | None:
    """The Box's stored state, such as ``started``, ``stopped`` or ``error``.

    The public status folds ERROR into ``unknown``, so the local stack reads the row.
    """
    if faults.STATE.is_dir():
        rows = faults.psql("select state from box where id = '" + box_id + "'")
        return rows[0][0] if rows else None
    body = request_full("GET", auth_context().v1(f"boxes/{box_id}")).body
    status = body.get("status") if isinstance(body, dict) else None
    return {"running": "started"}.get(status, status)


def wait_state(box_id: str, *states: str, timeout: float = 120) -> str:
    """Wait until the Box is in one of ``states`` and return it."""
    return faults.wait_until(lambda: box_state(box_id) in states and box_state(box_id),
                             f"Box {box_id} reaching {states}", timeout)


def force_remove(box_id: str) -> None:
    """Remove a Box the case created.

    A Box whose deletion failed is kept for a retry the API answers with its cause, so it goes back
    to being a stopped Box first. A Box still in a change waits for the change to end: the API
    refuses to delete one.
    """
    path = auth_context().v1(f"boxes/{box_id}") + "?force=true"
    try:
        if faults.STATE.is_dir():
            faults.psql(
                "update box set state = 'stopped', \"desiredState\" = 'stopped', pending = false, "
                "\"failureCode\" = null, \"errorReason\" = null "
                f"where id = '{box_id}' and state = 'error' and \"desiredState\" = 'destroyed'")
            faults.wait_until(lambda: not box_in_change(box_id), f"the change of Box {box_id} ending", 90)
        request_full("DELETE", path, timeout=120)
    except (OSError, ValueError, AssertionError):
        pass


def box_in_change(box_id: str) -> bool:
    """Whether the stored row says a lifecycle change of the Box is still pending."""
    rows = faults.psql(f"select pending from box where id = '{box_id}'")
    return bool(rows) and rows[0][0] == "t"


def running_box(**spec) -> str:
    """Create a Box and wait until it runs; the autouse fixture removes it."""
    reply = create_box(**spec)
    assert reply.status == 201, f"create did not succeed: {reply}"
    box_id = reply.body["box_id"]
    wait_state(box_id, "started")
    return box_id


def stopped_box(**spec) -> str:
    box_id = running_box(**spec)
    expect(request_full("POST", auth_context().v1(f"boxes/{box_id}/stop"), timeout=DEFAULT_TIMEOUT), 201)
    wait_state(box_id, "stopped")
    return box_id


def unknown_box_id() -> str:
    """A well-formed ID no Box has: Box IDs are 12 base62 characters."""
    alphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    return "".join(secrets.choice(alphabet) for _ in range(12))
