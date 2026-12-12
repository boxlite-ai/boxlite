"""Error-code cases of the stop interface: rows R144 to R151 of the plan."""

from __future__ import annotations

import faults
import pytest
from error_code_support import (
    answer_of,
    delete,
    deletion_failed,
    expect,
    expect_outage,
    failed_box,
    hold_stops,
    require_local_stack,
    running_box,
    send_and_wait,
    stop,
    stopped_box,
    unknown_box_id,
    wait_state,
)
from faults import Fail, StubRunner

pytestmark = pytest.mark.e2e

CUSTOMER_CAUSES = [
    pytest.param({"failureCode": "image_pull_failed", "errorReason": "manifest unknown"}, 422, "image_pull_failed",
                 id="image"),
    pytest.param({"failureCode": "invalid_argument", "errorReason": "invalid entrypoint"}, 400, "invalid_argument",
                 id="configuration"),
    pytest.param({"failureCode": "resource_exhausted", "errorReason": "disk quota exceeded", "recoverable": True},
                 429, "resource_exhausted", id="quota"),
]


def test_error_code_R144_stop_already_in_progress_is_a_conflict():
    require_local_stack()
    with StubRunner(on_job=hold_stops) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(stop, box_id)
            assert stub.wait_job("STOP_BOX", box_id), "the stub never claimed the stop job"
            expect(stop(box_id), 409, "invalid_state")
            answer_of(thread, answers)


def test_error_code_R144_stopped_box_cannot_be_stopped_again():
    box_id = stopped_box()
    expect(stop(box_id), 409, "invalid_state")


def test_error_code_R145_unknown_key_is_unauthenticated():
    box_id = stopped_box()
    expect(stop(box_id, token="not-a-key"), 401, "unauthenticated")


def test_error_code_R145_missing_key_is_unauthenticated():
    box_id = stopped_box()
    expect(stop(box_id, authorized=False), 401, "unauthenticated")


def test_error_code_R146_unknown_box_is_not_found():
    expect(stop(unknown_box_id()), 404, "not_found")


def test_error_code_R146_destroyed_box_is_not_found():
    box_id = stopped_box()
    expect(delete(box_id), 204)
    wait_state(box_id, "destroyed")
    expect(stop(box_id), 404, "not_found")


@pytest.mark.parametrize("columns,status,code", CUSTOMER_CAUSES)
def test_error_code_R147_failed_box_answers_with_its_recorded_cause(columns, status, code):
    require_local_stack()
    box_id = stopped_box()
    with failed_box(box_id, **columns):
        expect(stop(box_id), status, code)


@pytest.mark.parametrize("outcome,status,code", [
    pytest.param(Fail("Runner could not destroy the Box", code="engine_unavailable"), 503, "engine_unavailable",
                 id="platform"),
    pytest.param(Fail("unexpected failure inside the job"), 500, "internal", id="internal"),
])
def test_error_code_R148_box_whose_deletion_failed_is_not_treated_as_missing(outcome, status, code):
    require_local_stack()
    with StubRunner(on_job=lambda job: outcome) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            deletion_failed(stub, box_id)
            reply = expect(stop(box_id), status, code)
            assert reply.body["boxId"] == box_id and reply.body["jobStatus"] == "FAILED", reply.text[:300]


def test_error_code_R149_another_operation_holding_the_box_is_a_conflict():
    require_local_stack()
    box_id = running_box()
    # A checkpoint export holds a started Box this way while its job runs.
    with faults.rows_changed("box", f"id = '{box_id}'", pending=True):
        expect(stop(box_id), 409, "invalid_state")


def test_error_code_R150_failing_statement_is_a_database_outage():
    require_local_stack()
    box_id = running_box()
    with faults.query_fails("box", "UPDATE"):
        expect_outage(stop(box_id), "database_error")


def test_error_code_R150_postgres_down_is_a_database_outage():
    require_local_stack()
    box_id = running_box()
    with faults.dependency_down("postgres"):
        expect_outage(stop(box_id), "database_error")


def test_error_code_R151_corrupted_box_record_is_internal():
    require_local_stack()
    box_id = running_box()
    with faults.state_outside_enum(), faults.rows_changed(
        "box", f"id = '{box_id}'", state="e2e_unclassified"
    ):
        reply = expect(stop(box_id), 500, "internal")
        assert reply.retry_after is None, reply.headers
