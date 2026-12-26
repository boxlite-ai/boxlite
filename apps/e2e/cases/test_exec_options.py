"""E2E port of `src/boxlite/tests/exec_options.rs`.

Source verifies exec-time options (working_dir, env, tty) against the
local FFI runtime. Re-tests the same surface via REST, so any drop
or rename in the proxy controller surfaces.
"""
from __future__ import annotations

import asyncio
import json

import boxlite
import pytest

from conftest import drain
from preview import api


@pytest.mark.asyncio
async def test_exec_working_dir(rt, image):
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=True))
    try:
        ex = await box.exec("sh", ["-c", "pwd"], cwd="/tmp")
        out, _ = await drain(ex)
        rc = await asyncio.wait_for(ex.wait(), timeout=30)
        assert rc.exit_code == 0
        assert out.strip() == "/tmp", f"working_dir not honoured: {out!r}"
    finally:
        await rt.remove(box.id, force=True)


@pytest.mark.asyncio
async def test_exec_env_vars(rt, image):
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=True))
    try:
        ex = await box.exec(
            "sh", ["-c", "echo $MY_VAR"],
            env=[("MY_VAR", "boxlite-e2e")],
        )
        out, _ = await drain(ex)
        rc = await asyncio.wait_for(ex.wait(), timeout=30)
        assert rc.exit_code == 0
        assert "boxlite-e2e" in out, f"env var not propagated: {out!r}"
    finally:
        await rt.remove(box.id, force=True)


@pytest.mark.asyncio
async def test_exec_tty_collects_natural_exit_code(rt, image):
    """A TTY exec should still report the command's real exit code,
    not the TTY infrastructure's exit code."""
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=True))
    try:
        ex = await box.exec("sh", ["-c", "exit 7"], tty=True)
        await drain(ex)
        rc = await asyncio.wait_for(ex.wait(), timeout=30)
        assert rc.exit_code == 7, (
            f"TTY exec collapsed exit code: got {rc.exit_code}, expected 7"
        )
    finally:
        await rt.remove(box.id, force=True)


@pytest.mark.asyncio
async def test_exec_tty_missing_program_returns_127(rt, image):
    """A TTY rejection is a completed execution; its diagnostic uses the
    merged stdout stream rather than a separate stderr channel."""
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=True))
    try:
        ex = await box.exec("this-binary-does-not-exist-2026", [], tty=True)
        out, err = await drain(ex)
        rc = await asyncio.wait_for(ex.wait(), timeout=30)
        assert rc.exit_code == 127, f"TTY rejection exit code: {rc.exit_code}"
        assert "this-binary-does-not-exist-2026" in out, (
            f"TTY rejection diagnostic missing from stdout: {out!r}"
        )
        assert err == "", f"TTY rejection must not use stderr: {err!r}"
    finally:
        await rt.remove(box.id, force=True)


async def test_sync_exec_output_limits(box, e2e_auth):
    path = f"boxes/{box.id}/exec"
    for size in (1024, 1025):
        reply = await api(e2e_auth, "POST", path, {
            "command": "sh",
            "args": ["-c", f"printf '%0{size}d' 0; printf diagnostic >&2; exit 7"],
            "sync": True,
            "max_output_bytes": 1024,
        })
        assert reply.status == 200
        result = json.loads(reply.body)
        assert result["exit_code"] == 7
        assert result["stdout"] == "0" * 1024
        assert result["stdout_truncated"] is (size > 1024)
        assert result["stderr"] == "diagnostic"
        assert result["stderr_truncated"] is False

    invalid = await api(e2e_auth, "POST", path, {
        "command": "true", "sync": True, "max_output_bytes": 1023,
    })
    assert invalid.status == 400


async def test_sync_exec_timeout_leaves_box_usable(box, e2e_auth):
    path = f"boxes/{box.id}/exec"
    reply = await api(e2e_auth, "POST", path, {
        "command": "sleep", "args": ["10"], "sync": True, "timeout_seconds": 1,
    })
    assert reply.status == 408
    assert json.loads(reply.body)["code"] == "timeout"
    probe = await api(e2e_auth, "POST", path, {"command": "true", "sync": True})
    assert probe.status == 200
    assert json.loads(probe.body)["exit_code"] == 0
