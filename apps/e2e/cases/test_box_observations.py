"""Observe hosted Box state through HTTP while the SDK drives the lifecycle."""

import asyncio
import json
import os
import subprocess
import uuid
from datetime import datetime
from pathlib import Path

import pytest
from box_cleanup import remove_box
from conftest import drain, e2e_box_name, wait_for_box_state, wait_until_unlisted
from preview import api

import boxlite


async def _get(ctx, path):
    reply = await api(ctx, "GET", path)
    assert reply.status == 200, (path, reply.status)
    return json.loads(reply.body)


async def test_box_exists_by_id_and_name(rt, image, e2e_auth):
    name = e2e_box_name()
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False), name=name)
    path = f"boxes/{box.id}"
    try:
        by_name = await _get(e2e_auth, f"boxes/{name}")
        assert by_name["box_id"] == box.id
        by_id = await api(e2e_auth, "HEAD", path)
        named = await api(e2e_auth, "HEAD", f"boxes/{name}")
    finally:
        await remove_box(rt, box.id)

    assert not await wait_until_unlisted(rt, [box.id])
    deleted = await api(e2e_auth, "HEAD", path)
    assert all(not reply.body for reply in (by_id, named, deleted))
    assert (by_id.status, named.status, deleted.status) == (204, 204, 404)


@pytest.mark.timeout(300)
async def test_archived_box_usage_survives_delete(rt, image, e2e_auth):
    options = boxlite.BoxOptions(
        image=image, auto_remove=False, working_dir="/tmp",
        cpus=1, memory_mib=512, disk_size_gb=4,
    )
    box = await rt.create(options)
    path = f"boxes/{box.id}/usage"
    try:
        command = await box.exec("pwd", [])
        stdout, _ = await drain(command)
        assert (await command.wait()).exit_code == 0
        assert stdout.strip() == "/tmp"
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")

        # Closed periods move to the archive on a one-minute schedule.
        async with asyncio.timeout(135):
            while not (periods := (await _get(e2e_auth, path))["periods"]):
                await asyncio.sleep(3)
        starts = []
        for period in periods:
            start = datetime.fromisoformat(period["start_at"])
            assert start < datetime.fromisoformat(period["end_at"])
            starts.append(start)
            assert period["cpu"] == 1
            assert period["memory_gib"] == 0.5
            assert period["disk_gib"] == 4
        assert starts == sorted(starts)
    finally:
        await remove_box(rt, box.id)

    assert not await wait_until_unlisted(rt, [box.id])
    archived = (await _get(e2e_auth, path))["periods"]
    assert archived[: len(periods)] == periods


async def test_execution_controls_are_scoped_to_one_session(box, e2e_auth):
    path = f"boxes/{box.id}/executions"
    first = await box.exec("sleep", ["120"])
    second = await box.exec("sleep", ["120"])
    signalled = await api(e2e_auth, "POST", f"{path}/{first.id()}/signal", {"signal": 15})
    assert signalled.status == 204
    assert (await asyncio.wait_for(first.wait(), 15)).exit_code != 0
    assert (await _get(e2e_auth, f"{path}/{second.id()}"))["status"] == "running"
    killed = await api(e2e_auth, "DELETE", f"{path}/{second.id()}")
    assert killed.status == 204
    assert (await asyncio.wait_for(second.wait(), 15)).exit_code != 0
    assert (await api(e2e_auth, "GET", f"{path}/{second.id()}")).status == 404


async def test_rest_resize_reaches_guest_terminal(box, e2e_auth):
    command = await box.exec("sh", ["-c", "read token && stty size"], tty=True)
    path = f"boxes/{box.id}/executions/{command.id()}/resize"
    reply = await api(e2e_auth, "POST", path, {"rows": 41, "cols": 113})
    assert reply.status == 204
    await command.stdin().send_input(b"go\n")
    async with asyncio.timeout(15):
        stdout, _ = await drain(command)
        assert (await command.wait()).exit_code == 0
    assert "41 113" in stdout.splitlines()


async def test_live_execution_inventory_and_status(rt, image, e2e_auth):
    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False))
    path = f"boxes/{box.id}/executions"

    async def inventory():
        return (await _get(e2e_auth, path))["executions"]

    try:
        # Hold both commands on stdin so status never depends on a fixed sleep.
        commands = []
        exit_codes = (7, 0)
        for code in exit_codes:
            command = await box.exec("sh", ["-c", f"read token && exit {code}"])
            commands.append(command)
        ids = [cmd.id() for cmd in commands]
        assert len(set(ids)) == 2
        live = [item for item in await inventory() if item["execution_id"] in ids]
        assert [item["execution_id"] for item in live] == ids
        assert all(not item["is_main_session"] and not item["tty"] for item in live)
        for cmd, code in zip(commands, exit_codes, strict=True):
            status_path = f"{path}/{cmd.id()}"
            running = await _get(e2e_auth, status_path)
            assert running["execution_id"] == cmd.id()
            assert running["status"] == "running" and running.get("exit_code") is None
            await cmd.stdin().send_input(b"go\n")
            assert (await asyncio.wait_for(cmd.wait(), 15)).exit_code == code
            done = await _get(e2e_auth, status_path)
            assert (done["status"], done["exit_code"]) == ("completed", code)

        async with asyncio.timeout(15):
            while any(item["execution_id"] in ids for item in await inventory()):
                await asyncio.sleep(0.2)
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        assert await inventory() == []
        assert (await rt.get_info(box.id)).state.status == "stopped"
    finally:
        await remove_box(rt, box.id)


@pytest.mark.skipif(
    os.environ.get("BOXLITE_E2E_RUST_EXISTS") != "1",
    reason="Rust Box driver is built on dev only",
)
async def test_rust_box_exists_tracks_both_identifiers(rt, image, e2e_auth):
    if e2e_auth.auth != "api-key":
        pytest.skip("Rust driver requires API-key authentication")
    driver = Path(__file__).resolve().parents[3] / "target/debug/exists-rust"
    assert driver.is_file(), "Build the Rust driver with make build:e2e:drivers"
    name = e2e_box_name()

    def exists(box_id):
        result = subprocess.run(
            [str(driver), box_id, name],
            env={**os.environ, **e2e_auth.api_key_sdk_env()},
            timeout=30, capture_output=True, check=True,
        )
        return json.loads(result.stdout)

    box = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False), name=name)
    try:
        assert exists(box.id) == {"id": True, "name": True}
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        assert exists(box.id) == {"id": True, "name": True}
        assert (await rt.get_info(box.id)).state.status == "stopped"
    finally:
        await remove_box(rt, box.id)
    assert not await wait_until_unlisted(rt, [box.id])
    assert exists(box.id) == {"id": False, "name": False}


async def test_sdk_execution_inventory_and_recovered_handles(box):
    sessions = box.executions()
    with pytest.raises(boxlite.NotFoundError):
        await sessions.get(str(uuid.uuid4()))

    first = await box.exec("sh", ["-c", "read token && echo original && exit 7"])
    second = await box.exec("sh", ["-c", "read token && exit 0"])
    ids = {first.id(), second.id()}
    live = [item for item in await sessions.list() if item.execution_id in ids]
    assert len(live) == 2 and {item.execution_id for item in live} == ids
    assert all(not item.tty and not item.is_main_session for item in live)

    async with asyncio.timeout(30):
        control = await sessions.get(first.id())
        assert control.id() == first.id()
        await first.stdin().send_input(b"go\n")
        stdout, stderr = await drain(first)
        assert stdout.strip() == "original" and not stderr
        assert (await first.wait()).exit_code == 7
        assert (await control.wait()).exit_code == 7

        remaining = {item.execution_id for item in await sessions.list()}
        assert first.id() not in remaining and second.id() in remaining
        completed = await sessions.get(first.id())
        assert (await completed.wait()).exit_code == 7
        await second.stdin().send_input(b"go\n")
        assert (await second.wait()).exit_code == 0
        assert ids.isdisjoint(item.execution_id for item in await sessions.list())


async def test_provider_kill_unknown_execution(box, e2e_auth):
    path = f"boxes/{box.id}/executions/{uuid.uuid4()}"
    assert (await api(e2e_auth, "DELETE", path)).status == 404
    assert (await box.exec("true", sync=True)).exit_code == 0
