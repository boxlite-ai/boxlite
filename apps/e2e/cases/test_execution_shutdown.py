"""E2E port of `src/boxlite/tests/execution_shutdown.rs`.

Verifies the behaviour of exec and box state during/after box.stop():
pending exec.wait() should resolve, new exec attempts on a stopped
box with auto-resume disabled should be cleanly rejected (HTTP 409).
"""
from __future__ import annotations

import asyncio
import json

import boxlite
import pytest

from box_cleanup import remove_box
from conftest import drain, wait_for_box_state
from e2e_auth import auth_context, request_json
from preview import api


@pytest.mark.asyncio
async def test_wait_resolves_after_box_stop(rt, image):
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False))
    try:
        ex = await box.exec("sh", ["-c", "sleep 60"], None)
        # Stop the box while exec is still running. wait() should resolve
        # (with whatever exit code the runtime reports) within a few
        # seconds, not hang.
        await asyncio.sleep(0.5)
        await box.stop()
        try:
            rc = await asyncio.wait_for(ex.wait(), timeout=30)
            # Whatever exit code is fine; the point is it resolved.
            assert rc is not None
        except asyncio.TimeoutError:
            pytest.fail("ex.wait() did not resolve within 30s after box.stop()")
    finally:
        try:
            await rt.remove(box.id, force=True)
        except Exception:
            pass


@pytest.mark.asyncio
async def test_exec_on_stopped_box_is_typed_error(rt, image):
    """Disabled auto-resume refuses stopped exec through both SDK and HTTP."""
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False, auto_resume=False))
    try:
        ctx = auth_context()
        status, body = request_json("GET", ctx.v1(f"boxes/{box.id}"))
        assert status == 200 and body["auto_resume"] is False
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")

        with pytest.raises((boxlite.InvalidStateError, boxlite.StoppedError)):
            await box.exec("echo", ["must-not-run"])

        status, body = request_json(
            "POST", ctx.v1(f"boxes/{box.id}/exec"),
            {"command": "echo", "args": ["must-not-run"]},
        )
        assert status == 409, f"stopped exec returned HTTP {status}: {body}"
        assert (await rt.get_info(box.id)).state.status == "stopped"
    finally:
        try:
            await rt.remove(box.id, force=True)
        except Exception:
            pass


@pytest.fixture
async def stopped_resume_box(rt, image):
    options = boxlite.BoxOptions(image=image, auto_remove=False, auto_resume=True)
    box = await rt.create(options)
    try:
        seed = await box.exec("sh", ["-c", "printf persisted > /workspace/resume-marker"])
        await drain(seed)
        assert (await seed.wait()).exit_code == 0
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        yield box.id
    finally:
        await remove_box(rt, box.id)


async def _read_after_resume(ctx, box_id, tag):
    # Hit the proxy directly so an SDK start cannot satisfy the wake check.
    reply = await api(ctx, "POST", f"boxes/{box_id}/exec", {
        "command": "sh",
        "args": ["-c", 'cat /workspace/resume-marker && printf ":%s" "$1"', "sh", tag],
        "sync": True,
    })
    assert reply.status == 200, (tag, reply.status)
    result = json.loads(reply.body)
    assert result["exit_code"] == 0
    assert result["stdout"] == f"persisted:{tag}"


async def test_exec_auto_resumes_stopped_box(rt, stopped_resume_box, e2e_auth):
    await _read_after_resume(e2e_auth, stopped_resume_box, "single")
    await wait_for_box_state(rt, stopped_resume_box, "running")


async def test_concurrent_exec_auto_resume(rt, stopped_resume_box, e2e_auth):
    # Let every request finish before teardown, even if one fails.
    results = await asyncio.gather(
        *(_read_after_resume(e2e_auth, stopped_resume_box, str(i)) for i in range(3)),
        return_exceptions=True,
    )
    for result in results:
        if isinstance(result, BaseException):
            raise result
    await wait_for_box_state(rt, stopped_resume_box, "running")


async def test_provider_idle_resume(rt, image, e2e_auth):
    options = boxlite.BoxOptions(image=image, auto_stop=60, auto_delete=600, auto_resume=True)
    box = await rt.create(options)
    try:
        result = await box.exec("sh", ["-c", "printf persisted > /workspace/resume-marker"], sync=True)
        assert result.exit_code == 0
        await wait_for_box_state(rt, box.id, "stopped", timeout=120)
        await _read_after_resume(e2e_auth, box.id, "idle")
        await wait_for_box_state(rt, box.id, "running", timeout=30)
    finally:
        await remove_box(rt, box.id)
