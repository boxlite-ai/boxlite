"""Error-code cases of the start interface: rows R001 to R019 of the plan."""

from __future__ import annotations

import os

import faults
import pytest
from e2e_auth import request_full
from error_code_support import (
    answer_of,
    deletion_failed,
    expect,
    expect_outage,
    failed_box,
    hold,
    hold_starts,
    hold_stops,
    require_local_stack,
    running_box,
    send_and_wait,
    start,
    stop,
    stopped_box,
    suspended_organization,
    unknown_box_id,
)
from faults import Fail, StubRunner

pytestmark = pytest.mark.e2e


@pytest.mark.parametrize("outcome,status,code,recorded", [
    pytest.param(Fail("Runner lost the Box", code="engine_unavailable"), 503, "engine_unavailable",
                 "engine_unavailable", id="platform"),
    pytest.param(Fail("unexpected failure inside the job"), 500, "internal", "", id="internal"),
])
def test_error_code_R001_box_failed_by_a_platform_job(outcome, status, code, recorded):
    require_local_stack()
    with StubRunner(on_job=lambda job: outcome) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            # The accepted start answers with the job's failure.
            expect(start(box_id), status, code)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            # A later request reads the cause recorded with the failure.
            reply = expect(start(box_id), status, code)
            assert reply.body["boxId"] == box_id, reply.text[:300]
    assert faults.psql("select coalesce(\"failureCode\", '') from box where id = '" + box_id + "'") == [[recorded]]


def test_error_code_R002_key_without_start_permission():
    """A key that may only read cannot start a Box. The local stack has only the admin key."""
    readonly = os.environ.get("BOXLITE_E2E_READONLY_KEY")
    if not readonly:
        pytest.skip("no key without write:boxes is configured for this stack")
    box_id = stopped_box()
    expect(start(box_id, token=readonly), 403, "permission_denied")


def test_error_code_R002_suspended_organization():
    require_local_stack()
    box_id = stopped_box()
    organization = faults.psql("select \"organizationId\" from box where id = '" + box_id + "'")[0][0]
    with suspended_organization(organization):
        expect(start(box_id), 403, "permission_denied")


def test_error_code_R003_start_still_running_after_the_window_times_out():
    require_local_stack()
    with StubRunner(on_job=hold) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(start, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            # The window closed with the start still with the Runner; the answer names the Box.
            reply = expect(answer_of(thread, answers), 408, "timeout")
            assert reply.body["boxId"] == box_id, reply.text[:300]


def test_error_code_R004_start_while_a_stop_is_in_progress_is_a_conflict():
    require_local_stack()
    with StubRunner(on_job=hold_stops) as stub:
        box_id = running_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(stop, box_id)
            assert stub.wait_job("STOP_BOX", box_id), "the stub never claimed the stop job"
            expect(start(box_id), 409, "invalid_state")
            answer_of(thread, answers)


@pytest.mark.parametrize("columns,status,code", [
    pytest.param({"failureCode": "invalid_argument", "errorReason": "invalid image configuration"},
                 400, "invalid_argument", id="argument"),
    pytest.param({"failureCode": "engine_unavailable", "errorReason": "Runner unavailable"},
                 503, "engine_unavailable", id="platform"),
    pytest.param({"errorReason": "unexpected failure"}, 500, "internal", id="internal"),
])
def test_error_code_R004_failed_box_answers_with_its_recorded_cause(columns, status, code):
    require_local_stack()
    box_id = stopped_box()
    with failed_box(box_id, **columns):
        expect(start(box_id), status, code)


def test_error_code_R005_unknown_box_is_not_found():
    expect(start(unknown_box_id()), 404, "not_found")


@pytest.mark.parametrize("outcome,status,code", [
    pytest.param(Fail("Runner could not destroy the Box", code="engine_unavailable"), 503, "engine_unavailable",
                 id="platform"),
    pytest.param(Fail("unexpected failure inside the job"), 500, "internal", id="internal"),
])
def test_error_code_R006_box_whose_deletion_failed_is_not_treated_as_missing(outcome, status, code):
    require_local_stack()
    with StubRunner(on_job=lambda job: outcome) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            deletion_failed(stub, box_id)
            reply = expect(start(box_id), status, code)
            assert reply.body["boxId"] == box_id and reply.body["jobStatus"] == "FAILED", reply.text[:300]


@pytest.mark.parametrize("columns,status,code", [
    pytest.param({"failureCode": "image_pull_failed", "errorReason": "manifest unknown"}, 422, "image_pull_failed",
                 id="image"),
    pytest.param({"failureCode": "invalid_argument", "errorReason": "invalid entrypoint"}, 400, "invalid_argument",
                 id="configuration"),
    pytest.param({"failureCode": "resource_exhausted", "errorReason": "disk quota exceeded", "recoverable": True},
                 429, "resource_exhausted", id="quota"),
])
def test_error_code_R007_box_failed_by_its_image_configuration_or_quota(columns, status, code):
    require_local_stack()
    box_id = stopped_box()
    with failed_box(box_id, **columns):
        expect(start(box_id), status, code)


def test_error_code_R008_lost_change_is_unavailable():
    require_local_stack()
    box_id = stopped_box()
    # The Box wants to start but no job is working on it: the platform lost the task.
    with faults.rows_changed("box", f"id = '{box_id}'", pending=True, desiredState="started"):
        expect(start(box_id), 503, "engine_unavailable")


def test_error_code_R009_state_the_application_does_not_know_is_internal():
    require_local_stack()
    box_id = stopped_box()
    with faults.state_outside_enum(), faults.rows_changed(
        "box", f"id = '{box_id}'", state="e2e_unclassified"
    ):
        expect(start(box_id), 500, "internal")


def test_error_code_R010_box_deleted_while_start_waits():
    require_local_stack()
    deleting, deleted, cleaned = stopped_box(), stopped_box(), stopped_box()
    waiting = {}
    with StubRunner(on_job=hold_starts) as stub, \
            stub.assigned(deleting), stub.assigned(deleted), stub.assigned(cleaned):
        for box_id in (deleting, deleted, cleaned):
            waiting[box_id] = send_and_wait(start, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
        # A deletion still running, one that finished and one the platform failed with no customer
        # behind it: each reaches its waiting start when the window ends and the Box is read again.
        with faults.rows_changed("box", f"id = '{deleting}'", state="destroying", desiredState="destroyed"), \
                faults.rows_changed("box", f"id = '{deleted}'", state="destroyed", desiredState="destroyed"), \
                failed_box(cleaned, desiredState="destroyed", failureCode="engine_unavailable",
                           errorReason="Runner lost the Box"):
            expect(answer_of(*waiting[deleting]), 409, "invalid_state")
            expect(answer_of(*waiting[deleted]), 404, "not_found")
            expect(answer_of(*waiting[cleaned]), 503, "engine_unavailable")


@pytest.mark.parametrize("outcome,status,code", [
    pytest.param(Fail("no space left on device", code="engine_unavailable"), 503, "engine_unavailable",
                 id="host-disk"),
    pytest.param(Fail("disk quota exceeded", recoverable=True), 429, "resource_exhausted", id="customer-quota"),
])
def test_error_code_R011_R012_disk_failure_of_the_start_job(outcome, status, code):
    """R011 and R012: a start job that runs out of disk leaves its cause with the Box."""
    require_local_stack()
    with StubRunner(on_job=lambda job: outcome) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            expect(start(box_id), status, code)
            expect(start(box_id), status, code)


def test_error_code_R013_region_of_the_box_is_missing():
    require_local_stack()
    box_id = stopped_box()
    with faults.rows_changed("box", f"id = '{box_id}'", region="no-such-region"):
        expect(start(box_id), 500, "internal")


def test_error_code_R014_box_record_gone_while_start_waits():
    require_local_stack()
    with StubRunner(on_job=hold) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(start, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            # The row goes once the start is accepted, so the blocks cannot be merged.
            with faults.rows_removed("box", f"id = '{box_id}'"):
                expect(answer_of(thread, answers), 500, "internal")


def test_error_code_R015_runner_answers_typed_errors_to_the_api():
    """The Runner's own start route types what it refuses; the API's start jobs keep that cause."""
    require_local_stack()
    runner = os.environ["DEFAULT_RUNNER_API_URL"]
    token = os.environ["BOXLITE_RUNNER_TOKEN"]

    def runner_start(target: str) -> object:
        return request_full("POST", f"{runner}/boxes/{target}/start", body={}, token=token, timeout=120)

    expect(runner_start("e2e%5Cbox"), 400, "invalid_argument")
    expect(runner_start(unknown_box_id()), 404, "not_found")


@pytest.mark.parametrize("code,status", [
    pytest.param("invalid_state", 409, id="state-conflict"),
    pytest.param("invalid_argument", 400, id="argument"),
    pytest.param("not_found", 404, id="missing"),
])
def test_error_code_R015_start_job_keeps_the_runner_cause(code, status):
    require_local_stack()
    with StubRunner(on_job=lambda job: Fail("Runner rejected the start", code=code)) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            expect(start(box_id), status, code)
            expect(start(box_id), status, code)


def test_error_code_R016_failing_statement_is_a_database_outage():
    require_local_stack()
    box_id = stopped_box()
    with faults.query_fails("box", "UPDATE"):
        expect_outage(start(box_id), "database_error")


def test_error_code_R016_postgres_down_is_a_database_outage():
    require_local_stack()
    box_id = stopped_box()
    with faults.dependency_down("postgres"):
        expect_outage(start(box_id), "database_error")


def test_error_code_R017_redis_down_during_the_wait_is_unavailable():
    require_local_stack()
    box_id = stopped_box()
    with faults.dependency_down("redis"):
        expect_outage(start(box_id), "upstream_unavailable")


def test_error_code_R018_corrupted_box_record_is_internal():
    require_local_stack()
    box_id = stopped_box()
    with faults.state_outside_enum(), faults.rows_changed(
        "box", f"id = '{box_id}'", state="e2e_unclassified"
    ):
        reply = expect(start(box_id), 500, "internal")
        assert reply.retry_after is None, reply.headers


def test_error_code_R019_box_started_without_its_event_completes_the_start():
    require_local_stack()
    with StubRunner(on_job=hold) as stub:
        box_id = stopped_box()
        with stub.assigned(box_id):
            thread, answers = send_and_wait(start, box_id)
            assert stub.wait_job("START_BOX", box_id), "the stub never claimed the start job"
            # The Box is up, but the state event never reaches the waiting request.
            with faults.rows_changed("box", f"id = '{box_id}'", state="started"):
                reply = expect(answer_of(thread, answers), 201)
                assert reply.body["box_id"] == box_id and reply.body["status"] == "running", reply.text[:300]
