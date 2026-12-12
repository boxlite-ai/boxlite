"""Error-code cases of the attach upgrade: rows R084 to R114 of the plan.

R092 and R113 are defensive branches of the proxy and keep their cases at the upgrade boundary.
"""

from __future__ import annotations

import json
import socket
import uuid

import faults
import pytest
from e2e_auth import Handshake, auth_context, open_upgrade, request_full, upgrade_get
from error_code_support import (
    DEFAULT_TIMEOUT,
    answer_of,
    expect_outage,
    failed_box,
    hold,
    require_local_stack,
    running_box,
    send_and_wait,
    stopped_box,
    suspended_organization,
)
from faults import Reply, Silent, StubRunner, error_body

pytestmark = pytest.mark.e2e

PLATFORM_FAILURE = {"failureCode": "engine_unavailable", "errorReason": "Runner unavailable"}
UNCLASSIFIED = {"errorReason": "unexpected failure"}


def waiting_execution(box_id: str) -> str:
    """Start an execution that waits, and return its ID."""
    reply = request_full("POST", auth_context().v1(f"boxes/{box_id}/exec"),
                         body={"command": "sleep", "args": ["120"]}, timeout=DEFAULT_TIMEOUT)
    assert reply.status == 201, f"starting an execution failed: {reply}"
    return reply.body["execution_id"]


def upgrade(box_id: str, exec_id: str, *, tenant: str | None = None, ticket: str | None = None,
            keep: bool = False, timeout: float = DEFAULT_TIMEOUT, **headers) -> tuple[socket.socket | None,
                                                                                       Handshake]:
    """Send one attach upgrade as the SDK does, with the suite's credential; return the answer.

    ``keep`` leaves an accepted upgrade attached until the stream is closed.
    """
    path = f"/v1/{tenant or auth_context().path_prefix}/boxes/{box_id}/executions/{exec_id}/attach"
    if ticket:
        path += "?ticket=" + ticket
    sent = {} if ticket else {"Authorization": f"Bearer {auth_context().token}"}
    if keep:
        return open_upgrade(path, headers={**sent, **headers})
    return None, upgrade_get(path, headers={**sent, **headers}, timeout=timeout)


def attach(box_id: str, exec_id: str, **options) -> Handshake:
    return upgrade(box_id, exec_id, **options)[1]


def ticket(box_id: str, exec_id: str) -> object:
    """Trade the suite's credential for a one-time attach ticket."""
    return request_full("POST", auth_context().url_for(f"box/{box_id}/attach-tickets"),
                        body={"executionId": exec_id}, timeout=DEFAULT_TIMEOUT)


def refused(handshake: Handshake, status: int, code: str) -> dict:
    """Assert a refused upgrade: the status, the exact ``code`` and a JSON body; return the body."""
    assert handshake.status == status, f"expected HTTP {status}, got {handshake}"
    body = json.loads(handshake.body)
    assert body.get("code") == code, f"expected code {code!r}, got {handshake}"
    assert handshake.headers.get("content-type", "").startswith("application/json"), handshake.headers
    return body


def runner_of(box_id: str) -> str:
    return faults.psql(f"select \"runnerId\" from box where id = '{box_id}'")[0][0]


# The Runner names its reason in a header the proxy relays with the status.
def runner_refusal(status: int, message: str, code: str) -> Reply:
    return Reply(status, error_body(message, code), headers={"X-BoxLite-Error-Code": code})


# ─── R084-R092: the upgrade before any Runner is involved ────────────────────


def test_error_code_R084_execution_with_a_live_attachment_is_a_conflict():
    require_local_stack()
    box_id = running_box()
    exec_id = waiting_execution(box_id)
    stream, first = upgrade(box_id, exec_id, keep=True)
    try:
        assert first.status == 101, first
        refused(attach(box_id, exec_id), 409, "invalid_state")
    finally:
        stream.close()


def test_error_code_R085_unknown_execution_is_not_found():
    box_id = running_box()
    refused(attach(box_id, str(uuid.uuid4())), 404, "not_found")


@pytest.mark.parametrize("columns,status,code", [
    pytest.param(PLATFORM_FAILURE, 503, "engine_unavailable", id="platform"),
    pytest.param(UNCLASSIFIED, 500, "internal", id="internal"),
])
def test_error_code_R086_failed_box_meets_the_attach(columns, status, code):
    require_local_stack()
    box_id = stopped_box()
    with failed_box(box_id, **columns):
        refused(attach(box_id, str(uuid.uuid4())), status, code)


def test_error_code_R087_suspended_organization_refuses_the_attach():
    require_local_stack()
    box_id = stopped_box()
    organization = faults.psql("select \"organizationId\" from box where id = '" + box_id + "'")[0][0]
    with suspended_organization(organization):
        refused(attach(box_id, str(uuid.uuid4())), 403, "permission_denied")


def test_error_code_R088_attach_whose_readiness_wait_runs_out_is_504():
    require_local_stack()
    with StubRunner(on_job=hold) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            exec_id = str(uuid.uuid4())
            thread, answers = send_and_wait(attach, box_id, exec_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            handshake = answer_of(thread, answers)
            # The readiness wait ran out: nothing is connected, and the Box ID says whose.
            refused(handshake, 504, "timeout")
            assert json.loads(handshake.body)["boxId"] == box_id, handshake


@pytest.mark.parametrize("state,status,code", [
    pytest.param("destroying", 409, "invalid_state", id="being-deleted"),
    pytest.param("destroyed", 404, "not_found", id="deleted"),
])
def test_error_code_R089_box_deleted_before_the_attach(state, status, code):
    require_local_stack()
    box_id = stopped_box()
    with faults.rows_changed("box", f"id = '{box_id}'", state=state, desiredState="destroyed"):
        refused(attach(box_id, str(uuid.uuid4())), status, code)


def test_error_code_R090_box_that_cannot_resume_is_a_conflict():
    """An archived Box keeps its Runner and the resume flag, yet cannot be resumed."""
    require_local_stack()
    box_id = stopped_box(auto_resume=True)
    with faults.rows_changed("box", f"id = '{box_id}'", state="archived"):
        refused(attach(box_id, str(uuid.uuid4())), 409, "invalid_state")


def test_error_code_R091_dependency_outage_before_the_attach_is_unavailable():
    require_local_stack()
    box_id = stopped_box()
    with faults.dependency_down("redis"):
        refused(attach(box_id, str(uuid.uuid4())), 503, "upstream_unavailable")


# ─── R093-R100: credentials, tickets and the records behind the Box ──────────


def test_error_code_R093_ticket_exchange_whose_query_fails_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.dependency_down("postgres"):
        expect_outage(ticket(box_id, str(uuid.uuid4())), "database_error")


def test_error_code_R095_valid_credential_during_an_outage_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.dependency_down("postgres"):
        refused(attach(box_id, str(uuid.uuid4())), 503, "database_error")



def test_error_code_R095_ticket_whose_storage_is_down_is_unavailable():
    """A ticket is consumed before any other lookup, and the upgrade is not rate limited."""
    require_local_stack()
    box_id = running_box()
    exec_id = waiting_execution(box_id)
    issued = ticket(box_id, exec_id)
    assert issued.status == 200, issued
    with faults.dependency_down("redis"):
        refused(attach(box_id, exec_id, ticket=issued.body["ticket"], timeout=120), 503, "upstream_unavailable")


def test_error_code_R096_runner_refusing_the_platform_credential_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.service_config(runner={"BOXLITE_RUNNER_TOKEN": "e2e-other-runner-token"}):
        refused(attach(box_id, str(uuid.uuid4())), 502, "upstream_unavailable")


def test_error_code_R097_box_without_a_runner_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.rows_changed("box", f"id = '{box_id}'", runnerId=None):
        refused(attach(box_id, str(uuid.uuid4())), 503, "upstream_unavailable")


def test_error_code_R098_runner_record_of_the_box_is_gone():
    require_local_stack()
    box_id = running_box()
    with faults.runner_frozen(), faults.rows_removed("runner", f"id = '{runner_of(box_id)}'"):
        refused(attach(box_id, str(uuid.uuid4())), 500, "internal")


@pytest.mark.parametrize("answer,status,code", [
    pytest.param(runner_refusal(500, "box is not in the runtime", "internal"), 500, "internal", id="R099-lost"),
    pytest.param(runner_refusal(500, "runner instance not initialized", "internal"), 500, "internal",
                 id="R102-internal"),
    pytest.param(runner_refusal(503, "runtime is recovering", "upstream_unavailable"), 503,
                 "upstream_unavailable", id="R102-dependency"),
    pytest.param(Silent(), 504, "timeout", id="R105-no-handshake"),
    pytest.param(runner_refusal(500, "host is out of memory", "upstream_unavailable"), 503,
                 "upstream_unavailable", id="R106-platform-capacity"),
])
def test_error_code_runner_answer_reaches_the_attached_client(answer, status, code):
    require_local_stack()
    # The API keeps a fresh Runner connection open for two minutes before it answers 504.
    timeout = 150 if status == 504 else DEFAULT_TIMEOUT
    with StubRunner(on_http=lambda request: answer) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            refused(attach(box_id, str(uuid.uuid4()), timeout=timeout), status, code)


def test_error_code_R101_runtime_of_the_box_is_closed():
    require_local_stack()
    box_id = running_box()
    faults.shim_killed(box_id)
    refused(attach(box_id, str(uuid.uuid4())), 503, "upstream_unavailable")


def test_error_code_R103_runner_dependency_that_times_out():
    require_local_stack()
    box_id = running_box()
    with faults.shim_frozen(box_id):
        refused(attach(box_id, str(uuid.uuid4())), 504, "timeout")


@pytest.mark.parametrize("headers", [
    pytest.param({"Idempotency-Key": str(uuid.uuid4())}, id="idempotency-key"),
    pytest.param({"Upgrade": "websocket2"}, id="upgrade-header"),
])
def test_error_code_R108_upgrade_the_api_cannot_take(headers):
    box_id = running_box()
    refused(attach(box_id, str(uuid.uuid4()), **headers), 400, "invalid_argument")


# ─── R109-R114: reaching the Runner, and the tenant in the URL ───────────────


def test_error_code_R109_runner_that_cannot_be_reached_is_unavailable():
    require_local_stack()
    box_id = running_box()
    with faults.runner_frozen(), faults.rows_changed("runner", f"id = '{runner_of(box_id)}'",
                                                    apiUrl="http://127.0.0.1:9"):
        refused(attach(box_id, str(uuid.uuid4())), 502, "upstream_unavailable")


def test_error_code_R110_runner_without_an_address_is_internal():
    require_local_stack()
    box_id = running_box()
    with faults.runner_frozen(), faults.rows_changed("runner", f"id = '{runner_of(box_id)}'",
                                                    apiUrl="", proxyUrl=""):
        refused(attach(box_id, str(uuid.uuid4())), 500, "internal")

