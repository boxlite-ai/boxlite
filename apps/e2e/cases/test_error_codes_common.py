"""Error-code cases of the common layer: rows R158 to R183 of the plan.

R171 keeps its answer and gets no case: the gateway's 3600-second answer never reaches the API.
The Runner of this stack speaks API version 2, which the API hands jobs instead of calling for
lifecycle steps, so the calls of R158, R161, R164, R167 and R168 have no way in it.
"""

from __future__ import annotations

import json
import uuid

import faults
import pytest
from e2e_auth import auth_context, request_full
from error_code_support import (
    call,
    expect,
    expect_outage,
    named,
    require_local_stack,
    running_box,
    send_and_wait,
    stopped_box,
    wait_state,
)
from faults import Reply, Silent, StubRunner, error_body

pytestmark = pytest.mark.e2e

SYNC = {"command": "true", "sync": True}


def keyed_exec(box_id: str, key: str, body: dict | None = None):
    """A synchronous exec carrying an Idempotency-Key."""
    return call("POST", f"boxes/{box_id}/exec", body=SYNC if body is None else body,
                headers={"Idempotency-Key": key})


# ─── Credentials, organizations and what the API cannot read ─────────────────


def test_error_code_R159_credential_check_during_an_outage_is_not_a_refusal():
    require_local_stack()
    with faults.dependency_down("postgres"):
        # A credential the API has not cached is checked against the database by this request.
        faults.drop_lookups("api-key")
        reply = expect_outage(call("GET", "boxes"), "database_error")
        assert not [name for name in reply.headers if name.endswith("-failed-auth")], reply.headers


def test_error_code_R162_organization_query_that_fails_is_a_database_outage():
    require_local_stack()
    expect(call("GET", "boxes"), 200)
    with faults.dependency_down("postgres"):
        # The credential is already verified, so the organization read is the first query to fail.
        faults.drop_lookups("organization")
        expect_outage(call("GET", "boxes"), "database_error")


def test_error_code_R165_failed_credentials_are_exhausted():
    require_local_stack()
    limits = {"RATE_LIMIT_FAILED_AUTH_LIMIT": "3", "RATE_LIMIT_FAILED_AUTH_TTL": "5"}
    with faults.service_config(api=limits):
        faults.forget_failed_auth()
        # The third failure reaches the limit and blocks the address.
        for _ in range(2):
            expect(call("GET", "boxes", token="not-a-key"), 401, "unauthenticated")
        reply = expect(call("GET", "boxes", token="not-a-key"), 429, "resource_exhausted")
        assert reply.retry_after and reply.retry_after.isdigit(), reply.headers
        assert {name for name in reply.headers if name.startswith("x-ratelimit-")} == {
            "x-ratelimit-limit-failed-auth", "x-ratelimit-remaining-failed-auth",
            "x-ratelimit-reset-failed-auth"}, reply.headers
        # A blocked address is refused before its credential is looked at.
        expect(call("GET", "boxes"), 429, "resource_exhausted")
    faults.forget_failed_auth()


def test_error_code_R166_record_the_application_cannot_read_is_internal():
    require_local_stack()
    box_id = running_box()
    # The stored volumes are an object where the API expects a list.
    with faults.rows_changed("box", f"id = '{box_id}'", volumes="{}"):
        reply = expect(call("GET", f"boxes/{box_id}"), 500, "internal")
    assert reply.retry_after is None, reply.headers


@pytest.mark.parametrize("send", [
    pytest.param(lambda box_id: call("GET", f"boxes/{box_id}"), id="box-guard"),
    pytest.param(lambda box_id: call("GET", "boxes"), id="organization-guard"),
    pytest.param(lambda box_id: call("POST", "boxes", body=named()), id="create"),
])
def test_error_code_R176_database_connection_failure_is_always_a_database_outage(send):
    require_local_stack()
    box_id = running_box()
    # The credential is verified while the database is up, so the request reaches its own query.
    expect(call("GET", "boxes"), 200)
    with faults.dependency_down("postgres"):
        faults.drop_lookups("organization")
        expect_outage(send(box_id), "database_error")


def test_error_code_R177_organization_id_that_is_not_an_id_is_an_argument():
    url = auth_context().url_for("/v1/not-an-organization-id/boxes")
    expect(request_full("GET", url, timeout=30), 400, "invalid_argument")


def test_error_code_R178_body_that_is_not_json_is_an_argument():
    reply = call("POST", "boxes", raw=b'{"name": ', headers={"Content-Type": "application/json"})
    expect(reply, 400, "invalid_argument")


# ─── The platform in front of the request ────────────────────────────────────


def test_error_code_R169_maintenance_mode_refuses_every_route():
    require_local_stack()
    with faults.service_config(api={"MAINTENANCE_MODE": "true"}):
        expect(call("GET", "boxes"), 503, "upstream_unavailable")


def test_error_code_R170_audit_write_before_the_request_fails():
    """Audit writes are queued by default; a deployment makes them synchronous to refuse without them."""
    require_local_stack()
    box_id = stopped_box()
    with faults.service_config(api={"AUDIT_ASYNC_WRITES_ENABLED": "false"}), \
            faults.query_fails("audit_log", "INSERT"):
        expect_outage(call("POST", f"boxes/{box_id}/start"), "database_error")
    assert wait_state(box_id, "stopped", "starting", "started", timeout=30) == "stopped", "the start ran"


def test_error_code_R182_anonymous_rate_limit_storage_failure_is_unavailable():
    require_local_stack()
    limits = {"RATE_LIMIT_ANONYMOUS_LIMIT": "1000", "RATE_LIMIT_ANONYMOUS_TTL": "60"}
    with faults.service_config(api=limits), faults.dependency_down("redis"):
        end_session = auth_context().url_for("auth/end-session")
        expect_outage(request_full("GET", end_session, authorized=False, timeout=30), "upstream_unavailable")


def test_error_code_R183_body_over_the_limit_is_an_argument():
    box_id = running_box()
    body = {"command": "true", "env": {"padding": "x" * 110_000}}
    reply = call("POST", f"boxes/{box_id}/exec", raw=json.dumps(body).encode(),
                 headers={"Content-Type": "application/json"})
    expect(reply, 413, "invalid_argument")


# ─── Idempotent replay ───────────────────────────────────────────────────────


@pytest.mark.parametrize("key", ["not-a-uuid", ""])
def test_error_code_R180_idempotency_key_that_is_not_one_uuid(key):
    box_id = running_box()
    expect(keyed_exec(box_id, key), 400, "invalid_argument")


def test_error_code_R180_idempotency_key_on_a_body_that_is_not_json():
    box_id = running_box()
    reply = call("POST", f"boxes/{box_id}/exec", raw=b"command=true",
                 headers={"Content-Type": "text/plain", "Idempotency-Key": str(uuid.uuid4())})
    expect(reply, 400, "invalid_argument")


def test_error_code_R163_R179_replay_answers_with_its_reason():
    require_local_stack()
    unknown, pending = str(uuid.uuid4()), str(uuid.uuid4())
    refused = Reply(503, error_body("runtime is recovering", "upstream_unavailable"),
                    headers={"X-BoxLite-Error-Code": "upstream_unavailable"})
    reached: list[str] = []
    slow = {"command": "sleep 30", "sync": False}

    def answer(request) -> object:
        if b"sleep 30" in request.body:
            reached.append(request.path)
            return Silent()
        return refused

    with StubRunner(on_http=answer) as stub:
        unknown_box, pending_box = running_box(), running_box()
        with stub.assigned(unknown_box), stub.assigned(pending_box):
            # The Runner failed by the platform, so whether the command ran is not known.
            expect(keyed_exec(unknown_box, unknown), 503, "upstream_unavailable")
            unknown_outcome = expect(keyed_exec(unknown_box, unknown), 503, "idempotency_outcome_unknown")
            assert unknown_outcome.retry_after is None, unknown_outcome.headers
            expect(keyed_exec(unknown_box, unknown, {"command": "id", "sync": True}), 409,
                   "idempotency_request_mismatch")
            # The original is still with the Runner; the same request waits for its answer.
            thread, _answers = send_and_wait(keyed_exec, pending_box, pending, slow)
            faults.wait_until(lambda: reached, "the first request reaching the stub", 60)
            expect(keyed_exec(pending_box, pending, slow), 409, "idempotency_in_progress")
        # A key cannot be judged while its storage refuses the lookup; the rest of Redis keeps serving.
        with faults.redis_denied("eval"):
            unavailable = expect(keyed_exec(unknown_box, str(uuid.uuid4())), 503, "idempotency_storage_unavailable")
            assert unavailable.retry_after is None, unavailable.headers
    thread.join(60)
