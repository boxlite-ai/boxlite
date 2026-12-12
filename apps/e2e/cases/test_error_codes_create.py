"""Error-code cases of the create interface: rows R115 to R143 of the plan.

R117 and R141 keep their answer and get no case: the creation limit is unchanged, and the
3600-second answer comes from the gateway, not from the API.
"""

from __future__ import annotations

import contextlib
import json
import secrets
import time
import uuid

import faults
import pytest
from e2e_auth import ApiResponse, auth_context, request_full
from error_code_support import (
    DEFAULT_TIMEOUT,
    answer_of,
    create_box,
    expect,
    expect_outage,
    hold,
    named,
    require_local_stack,
    running_box,
    send_and_wait,
)
from faults import Fail, StubRunner

pytestmark = pytest.mark.e2e


@contextlib.contextmanager
def creating_runner(on_job):
    """A stub Runner that takes every new Box, while the real one is unschedulable."""
    with faults.runner_unschedulable(), StubRunner(schedulable=True, on_job=on_job) as stub:
        yield stub


def organization() -> str:
    """The authenticated organization: the API keys of the suite are bound to one."""
    return auth_context().path_prefix


# The API's words for a deployment that cannot accept this create at all, pinned verbatim.
NO_FILESTORE = ("Filestore is not configured", "unknown Filestore instance")


@contextlib.contextmanager
def ready_volume():
    """A ready volume of the organization, removed once the block ends."""
    reply = request_full("POST", auth_context().v1("volumes"),
                         body={"name": "e2e-volume-" + secrets.token_hex(4)}, timeout=60)
    if reply.status not in (200, 201, 202) and any(marker in reply.text for marker in NO_FILESTORE):
        pytest.skip("this stack has no Filestore instance to create a volume with")
    assert reply.status in (200, 201, 202), f"creating a volume failed: {reply}"
    volume_id = reply.body["id"]
    faults.wait_until(lambda: faults.psql(f"select state from volume where id = '{volume_id}'") == [["ready"]],
                      "the volume becoming ready", 120)
    try:
        yield volume_id
    finally:
        request_full("DELETE", auth_context().v1(f"volumes/{volume_id}") + "?force=true", timeout=120)


def checkpoints_enabled() -> bool:
    config = request_full("GET", "/v1/config", timeout=30)
    return config.status == 200 and config.body.get("capabilities", {}).get("checkpoints_enabled") is True


def require_checkpoint_storage() -> None:
    if not checkpoints_enabled():
        pytest.skip("this stack has no checkpoint storage")


@contextlib.contextmanager
def ready_checkpoint():
    """A ready checkpoint of a running Box; the checkpoint and the Box are gone once the block ends."""
    box_id = running_box()
    reply = request_full("POST", auth_context().v1("checkpoints"),
                         body={"source_box_id": box_id, "name": "e2e-checkpoint-" + secrets.token_hex(4)},
                         timeout=60)
    assert reply.status == 201, f"creating a checkpoint failed: {reply}"
    checkpoint_id = reply.body["id"]
    faults.wait_until(
        lambda: faults.psql(f"select state from checkpoint where id = '{checkpoint_id}'") == [["ready"]],
        "the checkpoint becoming ready", 180)
    try:
        yield checkpoint_id
    finally:
        request_full("DELETE", auth_context().v1(f"checkpoints/{checkpoint_id}"), timeout=120)


def from_checkpoint(checkpoint_id: str) -> ApiResponse:
    """POST a Box from a checkpoint; it inherits everything but its name."""
    return request_full("POST", auth_context().v1("boxes"), body={"checkpoint_id": checkpoint_id},
                        timeout=DEFAULT_TIMEOUT)


# ─── R115-R122: what the request itself decides ──────────────────────────────


def test_error_code_R115_create_still_waiting_after_the_window_times_out():
    require_local_stack()
    with creating_runner(hold) as stub:
        thread, answers = send_and_wait(create_box)
        job = stub.wait_job("CREATE_BOX")
        reply = expect(answer_of(thread, answers), 408, "timeout")
        # The window closed with the creation still with the Runner; the answer names the Box.
        box_id = reply.body["boxId"]
        assert box_id == job["resourceId"], reply.text[:300]


def test_error_code_R116_box_name_already_exists():
    name = "e2e duplicate " + secrets.token_hex(4)
    running_box(name=name)
    expect(create_box(name=name), 409, "already_exists")


@pytest.mark.parametrize("credential", ["missing", "unknown"])
def test_error_code_R118_key_missing_or_unknown(credential):
    reply = request_full("POST", auth_context().v1("boxes"), body=named(), timeout=DEFAULT_TIMEOUT,
                         authorized=credential != "missing", token="not-a-key" if credential == "unknown" else None)
    expect(reply, 401, "unauthenticated")


@pytest.mark.parametrize("spec", [
    pytest.param({"no_such_field": True}, id="unknown-field"),
    pytest.param({"cpus": 0}, id="cpu-zero"),
    pytest.param({"memory_mib": -1}, id="negative-memory"),
])
def test_error_code_R119_invalid_create_body(spec):
    expect(create_box(**spec), 400, "invalid_argument")


@pytest.mark.parametrize("cpus,status,code", [
    pytest.param(5, 429, "resource_exhausted", id="above-the-organization-limit"),
    pytest.param(17, 400, "invalid_argument", id="above-the-guest-kernel-limit"),
])
def test_error_code_R120_cpu_above_the_limits(cpus, status, code):
    """The suite's organization is limited to 4 CPUs per Box; above the kernel's 16 no limit applies."""
    expect(create_box(cpus=cpus), status, code)


def test_error_code_R121_unknown_volume_is_not_found():
    reply = request_full("POST", auth_context().v1("boxes"), timeout=DEFAULT_TIMEOUT,
                         body=named(volumes=[{"managed_volume": str(uuid.uuid4()), "guest_path": "/data"}]))
    expect(reply, 404, "not_found")


def test_error_code_R121_unknown_checkpoint_is_not_found():
    require_checkpoint_storage()
    expect(from_checkpoint(str(uuid.uuid4())), 404, "not_found")


def test_error_code_R122_no_runner_matches_the_request():
    """The one Runner of the stack is unschedulable, so none matches."""
    require_local_stack()
    with faults.runner_unschedulable():
        expect_outage(create_box(), "upstream_unavailable")


# ─── R123-R129: what the wait and the referenced resources meet ──────────────


def recorded_cause(box_id: str) -> list[list[str]]:
    return faults.psql("select coalesce(\"failureCode\", '') from box where id = '" + box_id + "'")


@pytest.mark.parametrize("outcome,status,code,recorded", [
    pytest.param(Fail("Runner lost the Box", code="engine_unavailable"), 503, "engine_unavailable",
                 "engine_unavailable", id="platform"),
    pytest.param(Fail("unexpected failure inside the job"), 500, "internal", "", id="internal"),
])
def test_error_code_R123_box_that_fails_by_the_platform_while_create_waits(outcome, status, code, recorded):
    require_local_stack()
    with creating_runner(lambda job: outcome):
        reply = expect(create_box(), status, code)
        assert reply.body["boxId"], reply.text[:300]
        assert recorded_cause(reply.body["boxId"]) == [[recorded]]


def test_error_code_R124_box_record_gone_while_create_waits():
    require_local_stack()
    with creating_runner(hold) as stub:
        thread, answers = send_and_wait(create_box)
        job = stub.wait_job("CREATE_BOX")
        # The request itself inserted the row, so the platform losing it is not a missing Box.
        with faults.rows_removed("box", f"id = '{job['resourceId']}'"):
            reply = expect(answer_of(thread, answers), 500, "internal")
    assert reply.body["boxId"] == job["resourceId"], reply.text[:300]


def test_error_code_R125_box_that_fails_by_its_image_while_create_waits():
    require_local_stack()
    with creating_runner(lambda job: Fail("MANIFEST_UNKNOWN: manifest unknown", code="image_pull_failed")):
        reply = expect(create_box(), 422, "image_pull_failed")
        assert recorded_cause(reply.body["boxId"]) == [["image_pull_failed"]]


@pytest.mark.parametrize("state,status,code", [
    pytest.param("creating", 409, "invalid_state", id="R126-in-a-change"),
    pytest.param("error", 503, "engine_unavailable", id="R129-failed-by-the-platform"),
])
def test_error_code_R126_R129_volume_that_is_not_ready(state, status, code):
    require_local_stack()
    with ready_volume() as volume_id, faults.rows_changed("volume", f"id = '{volume_id}'", state=state):
        expect(create_box(volumes=[{"managed_volume": volume_id, "guest_path": "/data"}]), status, code)


@pytest.mark.parametrize("state,status,code", [
    pytest.param("destroying", 409, "invalid_state", id="being-deleted"),
    pytest.param("destroyed", 404, "not_found", id="deleted"),
])
def test_error_code_R127_box_deleted_while_create_waits(state, status, code):
    require_local_stack()
    with creating_runner(hold) as stub:
        thread, answers = send_and_wait(create_box)
        job = stub.wait_job("CREATE_BOX")
        with faults.rows_changed("box", f"id = '{job['resourceId']}'", state=state, desiredState="destroyed"):
            reply = expect(answer_of(thread, answers), status, code)
    assert reply.body["boxId"] == job["resourceId"], reply.text[:300]


def test_error_code_R128_unverified_subscription_limit_is_unavailable():
    require_local_stack()
    # The stored limits equal the platform defaults, so only Commerce can verify a spec above
    # them, and the stack has no Commerce to ask.
    with faults.rows_changed("organization", f"id = '{organization()}'", max_cpu_per_box=4,
                             max_memory_per_box=8, max_disk_per_box=10):
        expect(create_box(cpus=5), 503, "upstream_unavailable")


# ─── R130-R143: the platform behind the request ──────────────────────────────


def test_error_code_R131_runner_no_longer_matches_the_checkpoint():
    require_checkpoint_storage()
    require_local_stack()
    with ready_checkpoint() as checkpoint_id, faults.runner_unschedulable():
        expect_outage(from_checkpoint(checkpoint_id), "upstream_unavailable")


def test_error_code_R132_checkpoint_that_lost_its_archive_is_internal():
    require_checkpoint_storage()
    require_local_stack()
    with ready_checkpoint() as checkpoint_id, faults.rows_changed(
            "checkpoint", f"id = '{checkpoint_id}'", archive=None):
        expect(from_checkpoint(checkpoint_id), 500, "internal")


def test_error_code_R133_organization_query_that_fails_is_a_database_outage():
    require_local_stack()
    with faults.dependency_down("postgres"):
        faults.drop_lookups("organization")
        expect_outage(create_box(), "database_error")


def test_error_code_R134_organization_row_gone_at_the_policy_read():
    require_local_stack()
    # The API keeps the policy for a minute in its process; the read that fills it must miss.
    time.sleep(61)
    # The guard admits the request on what it cached for ten seconds; the policy read goes to the row.
    request_full("GET", auth_context().v1("boxes"), timeout=30)
    with faults.rows_removed("organization", f"id = '{organization()}'", cached=False):
        expect(create_box(), 500, "internal")
    assert faults.psql("select count(*) from organization_user") == [["1"]], "the memberships are back"


def test_error_code_R135_default_region_of_the_organization_is_gone():
    require_local_stack()
    with faults.rows_changed("organization", f"id = '{organization()}'", defaultRegionId=str(uuid.uuid4())):
        expect(create_box(), 500, "internal")


@pytest.mark.parametrize("name,headers,status,code", [
    pytest.param("too-large", {"Content-Type": "application/json"}, 413, "invalid_argument"),
    pytest.param("latin1-charset", {"Content-Type": "application/json; charset=latin1"}, 415, "unsupported"),
    pytest.param("zstd", {"Content-Type": "application/json", "Content-Encoding": "zstd"}, 415, "unsupported"),
    pytest.param("not-brotli", {"Content-Type": "application/json", "Content-Encoding": "br"}, 400,
                 "invalid_argument"),
])
def test_error_code_R136_body_the_parser_cannot_take(name, headers, status, code):
    body = named(name="x" * 110_000) if name == "too-large" else named()
    reply = request_full("POST", auth_context().v1("boxes"), raw=json.dumps(body).encode(), headers=headers,
                         timeout=30)
    expect(reply, status, code)


def test_error_code_R137_image_catalog_of_the_organization_is_full():
    require_local_stack()
    held = faults.psql('select count(*) from image where "organizationId" = \'' + organization()
                       + "' and \"deletedAt\" is null")[0][0]
    with faults.rows_changed("organization", f"id = '{organization()}'", image_count_limit=int(held)):
        expect(create_box(image="docker.io/library/alpine@sha256:" + "0" * 64), 429, "resource_exhausted")


@pytest.mark.parametrize("fault,code", [
    pytest.param(lambda: faults.query_fails("box", "INSERT"), "database_error", id="failing-statement"),
    pytest.param(lambda: faults.dependency_down("postgres"), "database_error", id="postgres-down"),
    pytest.param(lambda: faults.dependency_down("redis"), "upstream_unavailable", id="redis-down"),
])
def test_error_code_R138_dependency_failure_on_the_create_path(fault, code):
    require_local_stack()
    with fault():
        expect_outage(create_box(), code)


def test_error_code_R139_database_fault_that_is_not_an_outage_is_internal():
    require_local_stack()
    with faults.query_fails("box", "INSERT", sqlstate="22P02"):
        reply = expect(create_box(), 500, "internal")
    assert reply.retry_after is None, reply.headers
