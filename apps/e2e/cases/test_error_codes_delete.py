"""Error-code cases of the delete interface: rows R152 to R157 of the plan."""

from __future__ import annotations

import faults
import pytest
from error_code_support import (
    answer_of,
    delete,
    deletion_failed,
    expect,
    expect_outage,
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


def test_error_code_R152_unknown_box_is_not_found():
    expect(delete(unknown_box_id()), 404, "not_found")


def test_error_code_R152_destroyed_box_is_not_found():
    box_id = stopped_box()
    expect(delete(box_id), 204)
    wait_state(box_id, "destroyed")
    expect(delete(box_id), 404, "not_found")


def test_error_code_R153_delete_while_a_change_is_in_progress_is_a_conflict():
    require_local_stack()
    with StubRunner(on_job=hold_stops) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(stop, box_id)
            assert stub.wait_job("STOP_BOX", box_id), "the stub never claimed the stop job"
            expect(delete(box_id), 409, "invalid_state")
            answer_of(thread, answers)


@pytest.mark.parametrize("outcome,status,code", [
    pytest.param(Fail("Runner could not destroy the Box", code="engine_unavailable"), 503, "engine_unavailable",
                 id="platform"),
    pytest.param(Fail("unexpected failure inside the job"), 500, "internal", id="internal"),
])
def test_error_code_R154_box_whose_deletion_failed_is_not_treated_as_missing(outcome, status, code):
    require_local_stack()
    with StubRunner(on_job=lambda job: outcome) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            deletion_failed(stub, box_id)
            reply = expect(delete(box_id), status, code)
            assert reply.body["boxId"] == box_id and reply.body["jobStatus"] == "FAILED", reply.text[:300]


def test_error_code_R155_delete_during_a_change_is_a_conflict():
    require_local_stack()
    box_id = stopped_box()
    # The Box is between two states, and its row no longer says a change is pending.
    with faults.rows_changed("box", f"id = '{box_id}'", state="starting", desiredState="started", pending=False):
        expect(delete(box_id), 409, "invalid_state")


def test_error_code_R155_state_the_application_does_not_know_is_internal():
    require_local_stack()
    box_id = stopped_box()
    with faults.state_outside_enum(), faults.rows_changed(
        "box", f"id = '{box_id}'", state="e2e_unclassified", pending=False
    ):
        expect(delete(box_id), 500, "internal")


def test_error_code_R156_failing_statement_is_a_database_outage():
    require_local_stack()
    box_id = stopped_box()
    with faults.query_fails("box", "UPDATE"):
        expect_outage(delete(box_id), "database_error")


def test_error_code_R156_postgres_down_is_a_database_outage():
    require_local_stack()
    box_id = stopped_box()
    with faults.dependency_down("postgres"):
        expect_outage(delete(box_id), "database_error")
