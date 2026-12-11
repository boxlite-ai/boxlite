"""One case per fault mechanism of ``lib/faults.py``, run against the real stack.

A mechanism is ready for the error-code cases when it changes what the running
services do and leaves the stack healthy afterwards. Each case records the
answer the API gives while the fault is active; the answer itself is the
subject of the ``test_error_codes_*.py`` cases.
"""

from __future__ import annotations

import logging

import faults
import pytest
from e2e_auth import auth_context, request_full
from error_code_support import (
    DEFAULT_TIMEOUT,
    require_local_stack,
    running_box,
    stopped_box,
    wait_state,
)
from faults import Closed, Fail, Raw, Reply, Silent, StubRunner, error_body

logger = logging.getLogger(__name__)
pytestmark = pytest.mark.e2e


def boxes() -> object:
    return request_full("GET", auth_context().v1("boxes"), timeout=20)


def box_status(box_id: str) -> str | None:
    body = request_full("GET", auth_context().v1(f"boxes/{box_id}"), timeout=20).body
    return body.get("status") if isinstance(body, dict) else None


def exec_true(box_id: str, timeout: float = 20) -> object:
    return request_full("POST", auth_context().v1(f"boxes/{box_id}/exec"),
                        body={"command": "true", "sync": True}, timeout=timeout)


def start(box_id: str) -> object:
    return request_full("POST", auth_context().v1(f"boxes/{box_id}/start"), timeout=DEFAULT_TIMEOUT)


def test_dependency_is_stopped_and_recreated():
    require_local_stack()
    before = boxes().status
    with faults.dependency_down("redis"):
        reply = boxes()
        logger.info("redis stopped: HTTP %s %s", reply.status, reply.text[:200])
        assert reply.status >= 500, f"the API served Boxes without Redis: {reply}"
        assert not faults.dependency_ready("redis")
    assert faults.dependency_ready("redis")
    assert boxes().status == before


def test_dependency_is_paused_and_resumed():
    require_local_stack()
    with faults.dependency_paused("redis"):
        try:
            reply = boxes()
            logger.info("redis paused: HTTP %s %s", reply.status, reply.text[:200])
        except OSError as error:
            logger.info("redis paused: no answer, %s", type(error).__name__)
    assert faults.dependency_ready("redis")
    assert boxes().status == 200


def test_rows_changed_restores_values_of_every_type():
    require_local_stack()
    where = "name = 'boxlite-e2e'"
    columns = '"lastChecked"::text, capabilities::text, unschedulable::text, "availabilityScore"::text'
    before = faults.psql(f"select {columns} from runner where {where}")
    with faults.rows_changed("runner", where, unschedulable=True, availabilityScore=0,
                             lastChecked="2000-01-01 00:00:00+00", capabilities=["sync-exec"]) as saved:
        assert faults.psql(f"select {columns} from runner where {where}") == [
            ["2000-01-01 00:00:00+00", '["sync-exec"]', "true", "0"]]
        assert saved == [[before[0][2], before[0][3], before[0][0], before[0][1]]], "values before the change"
    assert faults.psql(f"select {columns} from runner where {where}") == before, "restore changed the row"
    assert faults.runner_row()["unschedulable"] == "false"


def test_rows_removed_restores_what_went_with_the_rows():
    require_local_stack()
    box_id = running_box()
    activity = f"select count(*) from box_last_activity where \"boxId\" = '{box_id}'"
    membership = "select count(*) from organization_user"
    assert faults.psql(activity) == [["1"]], "a running Box keeps a last-activity row"
    # Deleting a Box cascades to its last-activity row, an organization to its memberships.
    with faults.rows_removed("box", f"id = '{box_id}'"), faults.rows_removed(
            "organization", f"id = '{auth_context().path_prefix}'", cached=False):
        assert faults.psql(activity) == [["0"]] and faults.psql(membership) == [["0"]], "not removed"
    assert faults.psql(activity) == [["1"]], "the row that went with the Box is back"
    assert faults.psql(membership) == [["1"]], "the memberships that went with the organization are back"
    assert box_status(box_id) in ("running", "stopped"), box_status(box_id)


def test_query_fails_fails_one_statement_and_is_removed():
    require_local_stack()
    box_id = stopped_box()
    with faults.query_fails("box", "UPDATE"):
        reply = start(box_id)
        logger.info("box updates fail: HTTP %s %s", reply.status, reply.text[:200])
        assert reply.status >= 500 and reply.code, f"a blocked update did not surface: {reply}"
    wait_state(box_id, "stopped")
    start(box_id)
    wait_state(box_id, "started")


def test_service_config_restarts_the_api_and_restores_it():
    require_local_stack()
    with faults.service_config(api={"MAINTENANCE_MODE": "true"}):
        reply = boxes()
        logger.info("maintenance mode: HTTP %s %s", reply.status, reply.text[:200])
        assert reply.code == "upstream_unavailable", f"the API ignored its changed environment: {reply}"
    assert boxes().status == 200


def test_shim_is_frozen_and_thawed():
    require_local_stack()
    box_id = running_box()
    assert exec_true(box_id).status == 200
    with faults.shim_frozen(box_id):
        try:
            reply = exec_true(box_id)
            logger.info("shim frozen: HTTP %s %s", reply.status, reply.text[:200])
        except OSError as error:
            logger.info("shim frozen: no answer, %s", type(error).__name__)
    faults.wait_until(lambda: exec_true(box_id).status == 200, "the Box answering exec again", 60)


def test_shim_is_killed():
    require_local_stack()
    box_id = running_box()
    faults.shim_killed(box_id)
    wait_state(box_id, "stopped", timeout=60)


def test_stub_runner_claims_jobs_and_answers_http():
    require_local_stack()
    stub = StubRunner(
        on_job=lambda job: Fail("stub cannot start", code="engine_unavailable"),
        on_http=lambda request: Reply(500, error_body("stub refused", "internal")),
    )
    with stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            reply = start(box_id)
            logger.info("stub failed the start job: HTTP %s %s", reply.status, reply.text[:300])
            assert stub.wait_job("START_BOX"), "the stub never claimed the start job"
            assert wait_state(box_id, "error", timeout=60) == "error"
            assert faults.psql("select \"failureCode\" from box where id = '" + box_id + "'") == [["engine_unavailable"]]

        live = running_box()
        with stub.assigned(live):
            reply = exec_true(live, timeout=60)
            logger.info("stub answered exec: HTTP %s %s", reply.status, reply.text[:300])
            assert reply.status >= 500, f"exec did not reach the stub: {reply}"
    assert faults.psql("select count(*) from runner where name = 'boxlite-e2e-stub'") == [["0"]]


def test_stub_runner_holds_a_job_and_serves_scripted_answers():
    require_local_stack()
    answers = iter([Silent(), Closed(), Raw(b"HTTP/1.1 500\r\nX-BoxLite-Error-Code: internal\r\n\r\n")])
    stub = StubRunner(on_job=lambda job: None, on_http=lambda request: next(answers))
    with stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            reply = start(box_id)
            logger.info("stub holds the start job: HTTP %s %s", reply.status, reply.text[:300])
            assert stub.wait_job("START_BOX") and box_status(box_id) not in ("running", "stopped")

        live = running_box()
        with stub.assigned(live):
            for name in ("silent", "closed", "raw"):
                try:
                    reply = exec_true(live)
                    logger.info("stub %s: HTTP %s %s", name, reply.status, reply.text[:200])
                except OSError as error:
                    logger.info("stub %s: no answer, %s", name, type(error).__name__)


def test_redis_denied_refuses_the_command_and_restores_it():
    require_local_stack()
    with faults.redis_denied("eval"):
        # redis-cli exits 0 on a server error, so the refusal is read from what it printed.
        assert "NOPERM" in faults.redis("eval", "return 1", "0"), "the command was still allowed"
        reply = boxes()
        logger.info("eval denied: HTTP %s %s", reply.status, reply.text[:200])
    assert faults.redis("eval", "return 1", "0") == "1"
    assert boxes().status == 200


def test_cached_lookups_are_dropped_and_refilled():
    require_local_stack()
    assert boxes().status == 200
    assert faults.redis("--scan", "--pattern", "api-key:validation:*").split()
    faults.drop_lookups("api-key")
    assert not faults.redis("--scan", "--pattern", "api-key:validation:*").split()
    faults.forget_failed_auth()
    assert boxes().status == 200
