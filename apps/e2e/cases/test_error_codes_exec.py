"""Error-code cases of the exec interface: rows R056 to R083 of the plan."""

from __future__ import annotations

import uuid

import faults
import pytest
from e2e_auth import ApiResponse
from error_code_support import (
    answer_of,
    call,
    expect,
    expect_outage,
    failed_box,
    hold,
    require_local_stack,
    running_box,
    send_and_wait,
    stopped_box,
    unknown_box_id,
)
from faults import Closed, Raw, Reply, StubRunner, error_body

pytestmark = pytest.mark.e2e

SYNC_TRUE = {"command": "true", "sync": True}


def exec_command(box_id: str, body: dict | None = None, **options) -> ApiResponse:
    return call("POST", f"boxes/{box_id}/exec", body=SYNC_TRUE if body is None else body, **options)


def executions(box_id: str) -> ApiResponse:
    return call("GET", f"boxes/{box_id}/executions")


def execution(box_id: str, exec_id: str) -> ApiResponse:
    return call("GET", f"boxes/{box_id}/executions/{exec_id}")


def signal(box_id: str, exec_id: str, number: int) -> ApiResponse:
    return call("POST", f"boxes/{box_id}/executions/{exec_id}/signal", body={"signal": number})


def resize(box_id: str, exec_id: str, cols: int, rows: int) -> ApiResponse:
    return call("POST", f"boxes/{box_id}/executions/{exec_id}/resize", body={"cols": cols, "rows": rows})


def started_execution(box_id: str) -> str:
    """Start an execution that waits, and return its ID."""
    reply = call("POST", f"boxes/{box_id}/exec", body={"command": "sleep", "args": ["120"]})
    assert reply.status == 201 and isinstance(reply.body, dict), f"starting an execution failed: {reply}"
    return reply.body["execution_id"]


PLATFORM_FAILURE = {"failureCode": "engine_unavailable", "errorReason": "Runner unavailable"}
UNCLASSIFIED = {"errorReason": "unexpected failure"}


@pytest.mark.parametrize("columns,status,code", [
    pytest.param(PLATFORM_FAILURE, 503, "engine_unavailable", id="platform"),
    pytest.param(UNCLASSIFIED, 500, "internal", id="internal"),
])
def test_error_code_R056_auto_resume_meets_a_failed_box(columns, status, code):
    require_local_stack()
    box_id = stopped_box()
    with failed_box(box_id, **columns):
        reply = expect(exec_command(box_id), status, code)
        assert reply.body["boxId"] == box_id, reply.text[:300]


@pytest.mark.parametrize("raw", [
    pytest.param(b'{"command": ', id="malformed-json"),
    pytest.param(b'{"command": 5}', id="wrong-type"),
    pytest.param(b'{"command": "id", "user": "no-such-user"}', id="unknown-user"),
])
def test_error_code_R057_invalid_exec_request_is_invalid_argument(raw):
    box_id = running_box()
    reply = call("POST", f"boxes/{box_id}/exec", raw=raw, headers={"Content-Type": "application/json"})
    expect(reply, 400, "invalid_argument")


def test_error_code_R058_stopped_box_without_auto_resume_is_a_conflict():
    box_id = stopped_box(auto_resume=False)
    reply = expect(exec_command(box_id), 409, "invalid_state")
    assert reply.retry_after is None, reply.headers


def test_error_code_R059_resume_that_outlives_its_window_times_out():
    require_local_stack()
    with StubRunner(on_job=hold) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(exec_command, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            # The window closed with the resume still with the Runner; the answer names the Box.
            reply = expect(answer_of(thread, answers), 408, "timeout")
            assert reply.body["boxId"] == box_id, reply.text[:300]


def test_error_code_R060_unknown_box_is_not_found():
    expect(exec_command(unknown_box_id()), 404, "not_found")


# R061 and R069: what the Runner answered legitimately reaches the customer, with its code filled in.
@pytest.mark.parametrize("answer,status,code,retry_after", [
    pytest.param(Reply(500, error_body("runner instance not initialized", "internal")), 500, "internal", None,
                 id="R061-internal"),
    pytest.param(Reply(500, b'{"message": "boom"}'), 500, "internal", None, id="R061-code-missing"),
    pytest.param(Reply(503, error_body("runtime is recovering", "upstream_unavailable")), 503,
                 "upstream_unavailable", None, id="R069-dependency"),
    pytest.param(Reply(503, error_body("runner is full", "upstream_unavailable"), {"Retry-After": "5"}), 503,
                 "upstream_unavailable", "5", id="R077-capacity"),
    pytest.param(Reply(429, error_body("too many requests", "resource_exhausted")), 429, "resource_exhausted",
                 None, id="R083-quota"),
])
def test_error_code_R061_R069_runner_answer_reaches_the_customer(answer, status, code, retry_after):
    require_local_stack()
    with StubRunner(on_http=lambda request: answer) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            reply = expect(exec_command(box_id), status, code)
            assert reply.retry_after == retry_after, reply.headers


def test_error_code_R062_runner_that_lost_the_assigned_box_is_unavailable():
    # The Runner answers 502 for a Box the API assigned it but its runtime does not hold.
    lost = Reply(502, error_body("assigned box is missing on the Runner", "upstream_unavailable",
                                 "ErrUpstreamUnavailable"))
    require_local_stack()
    with StubRunner(on_http=lambda request: lost) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            expect(exec_command(box_id), 502, "upstream_unavailable")
            expect(executions(box_id), 502, "upstream_unavailable")


@pytest.mark.parametrize("columns,status,code", [
    pytest.param(PLATFORM_FAILURE, 503, "engine_unavailable", id="platform"),
    pytest.param(UNCLASSIFIED, 500, "internal", id="internal"),
])
def test_error_code_R063_failed_box_without_auto_resume_answers_its_cause(columns, status, code):
    require_local_stack()
    box_id = stopped_box(auto_resume=False)
    with failed_box(box_id, **columns):
        expect(exec_command(box_id), status, code)


def test_error_code_R066_runner_row_of_the_box_is_missing_or_addressless():
    require_local_stack()
    with StubRunner(on_http=lambda request: Reply(200, b"{}")) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            with faults.rows_changed("runner", f"id = '{stub.id}'", apiUrl="", proxyUrl=""):
                expect(exec_command(box_id), 500, "internal")
            with faults.rows_removed("runner", f"id = '{stub.id}'"):
                expect(exec_command(box_id), 500, "internal")


def test_error_code_R067_box_deleted_while_exec_waits_for_its_resume():
    require_local_stack()
    deleting, deleted = stopped_box(), stopped_box()
    waiting = {}
    with StubRunner(on_job=hold) as stub, stub.assigned(deleting), stub.assigned(deleted):
        for box_id in (deleting, deleted):
            waiting[box_id] = send_and_wait(exec_command, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
        with faults.rows_changed("box", f"id = '{deleting}'", state="destroying", desiredState="destroyed"), \
                faults.rows_changed("box", f"id = '{deleted}'", state="destroyed", desiredState="destroyed"):
            expect(answer_of(*waiting[deleting]), 409, "invalid_state")
            expect(answer_of(*waiting[deleted]), 404, "not_found")


def test_error_code_R068_closed_runtime_is_unavailable():
    require_local_stack()
    box_id = running_box()
    faults.shim_killed(box_id)
    expect(exec_command(box_id), 503, "upstream_unavailable")


def test_error_code_R070_control_call_that_times_out_is_a_timeout():
    require_local_stack()
    box_id = running_box()
    exec_id = started_execution(box_id)
    with faults.shim_frozen(box_id):
        reply = expect(signal(box_id, exec_id, 15), 504, "timeout")
        assert reply.retry_after is None, reply.headers


def test_error_code_R072_runner_connection_fails_before_any_answer():
    require_local_stack()
    with StubRunner(on_http=lambda request: Closed()) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            reply = expect(exec_command(box_id), 502, "upstream_unavailable")
            assert reply.headers.get("content-type", "").startswith("application/json"), reply.headers
            with faults.rows_changed("runner", f"id = '{stub.id}'", apiUrl="http://127.0.0.1:9",
                                     proxyUrl="http://127.0.0.1:9"):
                expect(exec_command(box_id), 502, "upstream_unavailable")


def test_error_code_R073_runner_timeout_is_kept_with_its_retry_after():
    require_local_stack()
    late = Reply(504, error_body("runtime did not answer in time", "timeout", "ErrTimeout"), {"Retry-After": "3"})
    with StubRunner(on_http=lambda request: late) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            reply = expect(exec_command(box_id), 504, "timeout")
            assert reply.retry_after == "3", reply.headers


def test_error_code_R074_unknown_execution_is_not_found():
    box_id = running_box()
    exec_id = str(uuid.uuid4())
    expect(execution(box_id, exec_id), 404, "not_found")
    expect(signal(box_id, exec_id, 15), 404, "not_found")
    expect(resize(box_id, exec_id, 80, 24), 404, "not_found")


@pytest.mark.parametrize("route,body", [
    pytest.param("signal", {"signal": 99}, id="unknown-signal"),
    pytest.param("signal", {"signal": 9}, id="sigkill"),
    pytest.param("signal", {"signal": "fifteen"}, id="signal-not-a-number"),
    pytest.param("resize", {"cols": 0, "rows": 24}, id="zero-columns"),
])
def test_error_code_R074_refused_signal_or_resize_is_invalid_argument(route, body):
    box_id = running_box()
    exec_id = started_execution(box_id)
    reply = call("POST", f"boxes/{box_id}/executions/{exec_id}/{route}", body=body)
    expect(reply, 400, "invalid_argument")


@pytest.mark.parametrize("method,path", [
    pytest.param("GET", "boxes/{box_id}/exec", id="get-exec"),
    pytest.param("DELETE", "boxes/{box_id}/exec", id="delete-exec"),
    pytest.param("PUT", "boxes/{box_id}/executions/{exec_id}/signal", id="put-signal"),
])
def test_error_code_R075_other_methods_on_exec_are_not_allowed(method, path):
    box_id = running_box()
    exec_id = started_execution(box_id)
    reply = call(method, path.format(box_id=box_id, exec_id=exec_id))
    expect(reply, 405, "invalid_argument")
    assert reply.headers.get("allow") == "POST", reply.headers


def test_error_code_R076_postgres_down_is_a_database_outage():
    require_local_stack()
    box_id = running_box()
    with faults.dependency_down("postgres"):
        faults.drop_lookups("box")
        expect_outage(exec_command(box_id), "database_error")


def test_error_code_R079_sync_exec_on_a_runner_without_the_capability_is_unsupported():
    require_local_stack()
    with StubRunner(on_http=lambda request: Reply(200, b'{"exit_code": 0}')) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            with faults.rows_changed("runner", f"id = '{stub.id}'", capabilities=[]):
                expect(exec_command(box_id), 501, "unsupported")
            expect(exec_command(box_id, {"command": "true"}), 200)


@pytest.mark.parametrize("answer", [
    pytest.param(Raw(b"HTTP/1.1 nonsense\r\n\r\n"), id="invalid-http"),
    pytest.param(Reply(502, error_body("bad gateway", "upstream_unavailable", "ErrUpstreamUnavailable")), id="502"),
])
def test_error_code_R082_unusable_runner_answer_is_unavailable(answer):
    require_local_stack()
    with StubRunner(on_http=lambda request: answer) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            reply = expect(exec_command(box_id), 502, "upstream_unavailable")
            assert reply.headers.get("content-type", "").startswith("application/json"), reply.headers


def test_error_code_R065_runner_refusing_the_platform_credential_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.service_config(runner={"BOXLITE_RUNNER_TOKEN": "e2e-other-runner-token"}):
        reply = expect(exec_command(box_id), 502, "upstream_unavailable")
        assert reply.retry_after is None, reply.headers
