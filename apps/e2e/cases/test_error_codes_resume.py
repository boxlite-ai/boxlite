"""Error-code cases of the resume entry: rows R020 to R056 of the plan.

Start, exec, attach and preview share one resume when they bring a Box back. These cases drive
the preview entry ``ensure-ready`` and the exec path that resumes without a separate call.
"""

from __future__ import annotations

import os

import faults
import pytest
from e2e_auth import auth_context, request_full
from error_code_support import (
    DEFAULT_TIMEOUT,
    call,
    expect,
    failed_box,
    require_local_stack,
    running_box,
    stopped_box,
    suspended_organization,
)

pytestmark = pytest.mark.e2e

PLATFORM_FAILURE = {"failureCode": "engine_unavailable", "errorReason": "Runner unavailable"}
SYNC = {"command": "true", "sync": True}


def ensure_ready(box_id: str) -> object:
    """Ask the preview entry to resume the Box, as the preview proxy does before it dials a guest port.

    Only the proxy's own credential opens that entry.
    """
    proxy_key = os.environ["BOXLITE_E2E_PROXY_KEY"]
    return request_full("POST", auth_context().url_for(f"preview/{box_id}/ensure-ready"),
                        token=proxy_key, timeout=DEFAULT_TIMEOUT)


def test_error_code_R021_ready_check_on_a_failed_box_names_the_cause():
    require_local_stack()
    box_id = running_box()
    with failed_box(box_id, **PLATFORM_FAILURE):
        reply = expect(ensure_ready(box_id), 503, "engine_unavailable")
        assert reply.body.get("boxId") == box_id, reply
        assert reply.retry_after is None, reply.headers


def stored_lifecycle(box_id: str) -> list[list[str]]:
    """What the row says about the Box's state and whether a change was asked for."""
    return faults.psql(f"select state, \"desiredState\", pending from box where id = '{box_id}'")


def test_error_code_R022_suspended_organization_refuses_the_resume():
    require_local_stack()
    box_id = stopped_box()
    organization = faults.psql(f"select \"organizationId\" from box where id = '{box_id}'")[0][0]
    before = stored_lifecycle(box_id)
    with suspended_organization(organization):
        expect(ensure_ready(box_id), 403, "permission_denied")
        expect(call("POST", f"boxes/{box_id}/exec", body=SYNC), 403, "permission_denied")
    assert stored_lifecycle(box_id) == before, "a start was submitted for a suspended organization"
