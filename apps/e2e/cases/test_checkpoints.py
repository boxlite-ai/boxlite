"""Real REST/API/runner/VM checkpoint acceptance; requires configured storage.

The baseline case requires checkpoint support. Placement and upgrade cases use explicit fixtures.
This case uses checkpoint storage and multiple guest lifecycles, so it is
deliberately outside smoke tests.
"""

from __future__ import annotations

import asyncio
import os
import time
import uuid

import pytest
import pytest_asyncio
from box_cleanup import remove_box
from conftest import (
    E2E_AUTO_DELETE_SECONDS,
    E2E_AUTO_STOP_SECONDS,
    drain,
    wait_for_box_state,
)
from e2e_auth import request_json
from test_network_egress import REACHABLE_HOST, REACHABLE_URL, _reaches

import boxlite

LIFECYCLE_TIMEOUT_SECONDS = 30


async def wait_stopped(rt, key):
    async def wait():
        while True:
            info = await rt.get_info(key)
            assert info is not None, f"Box {key} disappeared before stopping"
            state = info.state.status
            assert state not in {"failed", "unknown"}, f"Box {key} entered {state} while stopping"
            if state == "stopped":
                return
            await asyncio.sleep(0.2)

    try:
        await asyncio.wait_for(wait(), timeout=LIFECYCLE_TIMEOUT_SECONDS)
    except asyncio.TimeoutError as error:
        raise AssertionError(f"Box {key} did not stop within {LIFECYCLE_TIMEOUT_SECONDS}s") from error


async def ready_checkpoint(checkpoints, key):
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        info = await checkpoints.get(key)
        assert info.state != "failed", f"Checkpoint {info.id} failed"
        if info.state == "ready":
            assert info.size_bytes > 0
            return info
        await asyncio.sleep(1)
    raise AssertionError(f"Checkpoint {key} did not become ready")


async def shell(box, command):
    execution = await box.exec("sh", ["-c", command])
    stdout, stderr = await drain(execution)
    result = await asyncio.wait_for(execution.wait(), timeout=30)
    assert result.exit_code == 0, (result.exit_code, stdout, stderr)
    return stdout


@pytest_asyncio.fixture
async def checkpoint_resources(rt):
    suffix = uuid.uuid4().hex[:12]
    names = {
        key: f"e2e-checkpoint-{key}-{suffix}"
        for key in ["source", "copy", "archive"]
    }
    owned = set()
    yield names, owned
    if not owned:
        return
    failures = []
    # Removing the copy first also releases failed import-use records.
    for key in ["copy", "source"]:
        try:
            await remove_box(rt, names[key], timeout=LIFECYCLE_TIMEOUT_SECONDS)
        except Exception as error:
            failures.append(f"{names[key]}: {error}")
    try:
        await rt.checkpoints.remove(names["archive"], force=True)
    except Exception as error:
        failures.append(f"{names['archive']}: {error}")
    assert not failures, "Checkpoint E2E cleanup failed: " + "; ".join(failures)


@pytest.mark.e2e
@pytest.mark.asyncio
async def test_checkpoint_archive_survives_source_deletion_and_creates_boxes(
    rt, image, checkpoint_resources
):
    status, config = await asyncio.to_thread(request_json, "GET", "/v1/config")
    assert (
        status == 200
        and config
        and config.get("capabilities", {}).get("checkpoints_enabled") is True
    ), "Deploy this branch's API/runner and configure checkpoint storage before running this case"
    names, owned = checkpoint_resources
    owned.update(names.values())
    marker = uuid.uuid4().hex
    source = await rt.create(
        boxlite.BoxOptions(
            image=image, cpus=1, memory_mib=512,
            env=[("CHECKPOINT_E2E", marker)],
        ),
        name=names["source"],
    )
    await shell(
        source,
        "mkdir -p /workspace; "
        "printf '%s' \"$CHECKPOINT_E2E\" > /workspace/checkpoint-e2e.txt; sync",
    )
    assert await _reaches(source, REACHABLE_URL)
    await source.network.update_outbound(boxlite.OutboundNetworkSpec(deny_net=[REACHABLE_HOST]))
    assert not await _reaches(source, REACHABLE_URL)
    checkpoint = await capture(
        rt, source, names["archive"], options=boxlite.CheckpointOptions(kind="disk")
    )
    assert checkpoint.kind == "disk"
    # The immutable archive must retain the captured disk, not this later write.
    source = await rt.get(source.id)
    await source.start()
    await shell(source, "printf changed-after-capture > /workspace/checkpoint-e2e.txt; sync")
    await remove_box(rt, source.id)
    assert (await rt.checkpoints.get(checkpoint.id)).state == "ready"

    copy = await rt.create(
        boxlite.BoxOptions(checkpoint=checkpoint.id), name=names["copy"]
    )
    assert copy.id != source.id
    copy_info = await rt.get_info(copy.id)
    assert copy_info is not None
    assert copy_info.network.outbound.deny_net == [REACHABLE_HOST]
    assert copy_info.auto_stop == E2E_AUTO_STOP_SECONDS
    assert copy_info.auto_delete == E2E_AUTO_DELETE_SECONDS
    read_captured = (
        "printf '%s\n%s\n' \"$CHECKPOINT_E2E\" \"$BOXLITE_BOX_ID\"; "
        "cat /workspace/checkpoint-e2e.txt"
    )
    assert await shell(copy, read_captured) == f"{marker}\n{copy.id}\n{marker}"

    assert not await _reaches(copy, REACHABLE_URL)
    await copy.network.update_outbound(boxlite.OutboundNetworkSpec(deny_net=[]))
    assert await _reaches(copy, REACHABLE_URL)

    await rt.checkpoints.remove(checkpoint.id)
    with pytest.raises(boxlite.NotFoundError):
        await rt.checkpoints.get(checkpoint.id)
    assert await shell(copy, "cat /workspace/checkpoint-e2e.txt") == marker


async def placement(box):
    status, body = await asyncio.to_thread(request_json, "GET", f"/box/{box.id}")
    runner = (body or {}).get("runnerId")
    assert status == 200 and isinstance(runner, str) and runner, (
        f"Cannot verify Runner placement for {box.id} (HTTP {status})"
    )
    return runner, body


async def managed_runner(box):
    runner, _ = await placement(box)
    await shell(box, """
        test -x /opt/boxlite/agents/codex/bin/codex &&
        test -x /opt/boxlite/agents/opencode/opencode &&
        awk '$5 == "/opt/boxlite/agents" && $6 ~ /^ro,/ { found=1 }
             END { exit !found }' /proc/self/mountinfo
    """)
    return runner


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(600)
@pytest.mark.skipif(
    os.getenv("BOXLITE_E2E_CROSS_RUNNER") != "1",
    reason="requires two eligible Runners with managed agents",
)
async def test_cross_runner_checkpoint_with_managed_agents(rt, image, checkpoint_resources):
    names, owned = checkpoint_resources
    owned.update(names.values())
    source = await rt.create(
        boxlite.BoxOptions(image=image, cpus=1, memory_mib=512), name=names["source"]
    )
    source_runner = await managed_runner(source)
    marker = uuid.uuid4().hex
    await shell(source, f"mkdir -p /workspace && echo {marker} > /workspace/probe && sync")
    checkpoint = await capture(rt, source, names["archive"])
    await remove_box(rt, source.id)
    await restore_elsewhere(rt, checkpoint.id, names["copy"], source_runner, marker)


async def exercise_codex(box, *, legacy):
    # Use the installed release on each side of the transfer, without a model request.
    layout = "test ! -L boxlite.token" if legacy else (
        'test "$(readlink boxlite.token)" = /dev/shm/boxlite-codex/boxlite.token'
    )
    await shell(box, f"""
        set -eu
        export CODEX_HOME=/workspace/.e2e-codex
        dir=/opt/boxlite/agents/codex
        test "$(sh "$dir/setup.sh")" = stopped
        cd "$CODEX_HOME"
        test -s boxlite.token
        {layout}
        test "$(sh "$dir/start.sh")" = live
        test "$(sh "$dir/setup.sh")" = live
        sync
    """)


async def restore_elsewhere(rt, checkpoint_id, name, source_runner, marker):
    # Only a successful same-Runner restore may retry.
    for _ in range(5):
        copy = await rt.create(boxlite.BoxOptions(checkpoint=checkpoint_id), name=name)
        destination = await managed_runner(copy)
        assert await shell(copy, 'printf "%s" "$BOXLITE_BOX_ID"') == copy.id
        assert (await shell(copy, "cat /workspace/probe")).strip() == marker
        if destination != source_runner:
            print(f"Checkpoint {checkpoint_id} restored from {source_runner} to {destination}")
            return copy, destination
        await remove_box(rt, copy.id)
    pytest.skip(f"Cross-Runner restore unverified: all five restores landed on source Runner {source_runner}")


async def capture(rt, box, name, *, options=None):
    await box.stop()
    await wait_stopped(rt, box.id)
    checkpoint = await rt.checkpoints.create(box.id, name, options=options)
    return await ready_checkpoint(rt.checkpoints, checkpoint.id)


async def restart(rt, box):
    await box.stop()
    await wait_stopped(rt, box.id)
    box = await rt.get(box.id)
    await box.start()
    return box


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(300)
@pytest.mark.parametrize("kind", ["legacy_agent", "no_agent"])
async def test_legacy_agent_checkpoint_restore_and_restart(rt, kind):
    key = os.getenv(f"BOXLITE_E2E_{kind.upper()}_CHECKPOINT")
    if not key:
        pytest.skip(f"requires a {kind} disk checkpoint")
    checkpoint = await rt.checkpoints.get(key)
    assert checkpoint.state == "ready"
    name = f"e2e-checkpoint-upgrade-{uuid.uuid4().hex[:12]}"
    try:
        copy = await rt.create(boxlite.BoxOptions(checkpoint=checkpoint.id), name=name)
        for boot in range(2):
            if boot:
                copy = await restart(rt, copy)
            if kind == "legacy_agent":
                await managed_runner(copy)
            else:
                await shell(copy, """
                    awk '$5 == "/opt/boxlite/agents" || index($5, "/opt/boxlite/agents/") == 1 { found=1 }
                         END { exit found+0 }' /proc/self/mountinfo
                """)
            assert await shell(copy, 'printf "%s" "$BOXLITE_BOX_ID"') == copy.id
            assert (await shell(copy, "cat /workspace/probe")).strip() == kind.replace("_", "-") + "-checkpoint"
    finally:
        await remove_box(rt, name)
    assert (await rt.checkpoints.get(checkpoint.id)).state == "ready"


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(1200)
async def test_legacy_agent_box_restart_and_two_transfers(rt, checkpoint_resources):
    key = os.getenv("BOXLITE_E2E_LEGACY_AGENT_BOX")
    if not key:
        pytest.skip("requires a running pre-upgrade test Box")
    box = await rt.get(key)
    marker = "legacy-agent-checkpoint"
    assert (await shell(box, "cat /workspace/probe")).strip() == marker
    runner = await managed_runner(box)
    box = await restart(rt, box)
    assert await managed_runner(box) == runner
    await exercise_codex(box, legacy=True)
    names, owned = checkpoint_resources
    for index, target in enumerate(("source", "copy")):
        try:
            owned.update(names.values())
            checkpoint = await capture(rt, box, names["archive"])
        finally:
            if index == 0:
                await (await rt.get(box.id)).start()
        if index:
            await remove_box(rt, box.id)
        box, runner = await restore_elsewhere(rt, checkpoint.id, names[target], runner, marker)
        await exercise_codex(box, legacy=False)
        if index == 0:
            await rt.checkpoints.remove(checkpoint.id)
            names["archive"] += "-second"
            box = await restart(rt, box)
            assert await managed_runner(box) == runner


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(720)
@pytest.mark.parametrize("kind", ["legacy", "direct", "volume"])
async def test_agent_box_migration(rt, kind):
    key = os.getenv(f"BOXLITE_E2E_MIGRATE_{kind.upper()}_BOX")
    if not key:
        pytest.skip(f"requires a dedicated {kind} Box and a scheduled source Runner drain")
    box = await rt.get(key)
    marker = f"e2e-migrate-{kind}"
    assert (await shell(box, "cat /workspace/probe")).strip() == marker
    source = await managed_runner(box)
    _, before = await placement(box)
    if kind == "legacy":
        await exercise_codex(box, legacy=True)
    if kind == "volume":
        assert any(v["mountPath"] == "/data" for v in before["volumes"])
        probe = f"/data/e2e-{uuid.uuid4().hex}"
        await shell(box, f"echo {marker} > {probe} && sync")
    await box.stop()
    await wait_stopped(rt, box.id)
    print(f"Waiting for drain of Runner {source} to move Box {box.id}", flush=True)
    async with asyncio.timeout(600):
        while (await placement(box))[0] == source:
            await asyncio.sleep(3)
    moved = await rt.get(box.id)
    await moved.start()
    assert moved.id == box.id and await managed_runner(moved) != source
    if kind == "legacy":
        await exercise_codex(moved, legacy=False)
    assert (await shell(moved, "cat /workspace/probe")).strip() == marker
    if kind == "volume":
        _, after = await placement(moved)
        assert after["volumes"] == before["volumes"]
        assert (await shell(moved, f"cat {probe}")).strip() == marker
        await shell(moved, f"rm {probe} && sync")


@pytest.mark.e2e
async def test_checkpoint_inventory_tracks_archive(rt, image, checkpoint_resources):
    names, owned = checkpoint_resources
    owned.update(names.values())
    source = await rt.create(boxlite.BoxOptions(image=image, auto_remove=False), name=names["source"])
    await shell(source, "sync")
    checkpoint = await capture(rt, source, names["archive"])
    listed = [item for item in await rt.checkpoints.list() if item.id == checkpoint.id]
    assert len(listed) == 1
    assert listed[0].name == names["archive"]
    assert listed[0].source_box_id == source.id
    assert listed[0].state == "ready"
    assert listed[0].size_bytes == checkpoint.size_bytes

    await remove_box(rt, source.id)
    retained = [item for item in await rt.checkpoints.list() if item.id == checkpoint.id]
    assert len(retained) == 1
    assert retained[0].name == names["archive"]
    assert retained[0].state == "ready"
    await rt.checkpoints.remove(checkpoint.id)
    assert all(item.id != checkpoint.id for item in await rt.checkpoints.list())


@pytest.mark.timeout(600)
async def test_provider_sibling_restores(rt, image, checkpoint_resources):
    """Two disk restores inherit the same tree and can diverge independently."""
    names, owned = checkpoint_resources
    owned.update(names.values())
    source = await rt.create(boxlite.BoxOptions(image=image), name=names["source"])
    await shell(source, "mkdir -p /workspace/nested && printf one > /workspace/a && "
                        "printf two > /workspace/nested/b && sync")
    checkpoint = await capture(
        rt, source, names["archive"], options=boxlite.CheckpointOptions(kind="disk")
    )
    await remove_box(rt, source.id)
    left = await rt.create(boxlite.BoxOptions(checkpoint=checkpoint.id), name=names["copy"])
    right = await rt.create(boxlite.BoxOptions(checkpoint=checkpoint.id))
    try:
        assert len({source.id, left.id, right.id}) == 3
        read = "cat /workspace/a /workspace/nested/b"
        assert await shell(left, read) == "onetwo"
        assert await shell(right, read) == "onetwo"
        await shell(left, "printf changed > /workspace/nested/b")
        assert await shell(left, read) == "onechanged"
        assert await shell(right, read) == "onetwo"
    finally:
        await remove_box(rt, right.id)


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(360)
@pytest.mark.parametrize("policy_source", ["ordinary", "create", "update"])
async def test_full_memory_checkpoint_preserves_live_state_on_restore(
    rt, image, checkpoint_resources, policy_source
):
    status, config = await asyncio.to_thread(request_json, "GET", "/v1/config")
    assert status == 200 and isinstance(config, dict), (
        f"Cannot inspect /v1/config capabilities (HTTP {status})"
    )
    capabilities = config.get("capabilities") or {}
    checkpoints_enabled = capabilities.get("checkpoints_enabled") is True
    memory_enabled = capabilities.get("memory_checkpoints_enabled") is True
    if os.getenv("BOXLITE_E2E_REQUIRE_FULL_CHECKPOINT") == "1":
        assert checkpoints_enabled and memory_enabled, (
            "Enable CHECKPOINTS_ENABLED=true and MEMORY_CHECKPOINTS_ENABLED=true "
            "with a native memory-checkpoint Runner before running this case"
        )
    elif not memory_enabled:
        pytest.skip("requires capabilities.memory_checkpoints_enabled=true")
    else:
        assert checkpoints_enabled, (
            "capabilities.memory_checkpoints_enabled requires capabilities.checkpoints_enabled=true"
        )

    names, owned = checkpoint_resources
    owned.update(names.values())
    token = uuid.uuid4().hex
    disk_marker = f"disk-{token}"
    mem_marker = f"mem-{token}"
    options = {}
    blocked = boxlite.OutboundNetworkSpec(deny_net=[REACHABLE_HOST])
    if policy_source == "create":
        options["network"] = boxlite.NetworkSpec(outbound=blocked)
    source = await rt.create(
        boxlite.BoxOptions(
            image=image,
            cpus=1,
            memory_mib=512,
            env=[("CHECKPOINT_FULL_E2E", token)],
            **options,
        ),
        name=names["source"],
    )
    pid = (
        await shell(
            source,
            f"""
            set -eu
            test "$(awk '$5 == "/dev/shm" {{ for (i = 1; i <= NF; i++) if ($i == "-") {{ print $(i + 1); exit }} }}' /proc/self/mountinfo)" = tmpfs
            mkdir -p /workspace
            printf '%s' '{disk_marker}' > /workspace/ckpt-disk.txt
            sync
            sh -c 'printf "%s" "$1" > /dev/shm/ckpt-live && sleep 300; :' _ '{mem_marker}' </dev/null >/dev/null 2>&1 &
            pid=$!
            printf '%s' "$pid" > /dev/shm/ckpt-live.pid
            i=0
            while [ ! -s /dev/shm/ckpt-live ] && [ "$i" -lt 50 ]; do
                sleep 0.1
                i=$((i + 1))
            done
            test "$(cat /dev/shm/ckpt-live)" = '{mem_marker}'
            kill -0 "$pid"
            tr '\\000' ' ' < "/proc/$pid/cmdline" | grep -F '{mem_marker}' >/dev/null
            printf '%s' "$pid"
            """,
        )
    ).strip()
    assert pid.isdigit() and int(pid) > 0, f"Unexpected background PID: {pid!r}"

    # Full checkpoints capture live RAM and device state from a running Box.
    await wait_for_box_state(
        rt, source.id, "running", timeout=LIFECYCLE_TIMEOUT_SECONDS
    )
    if policy_source == "update":
        assert await _reaches(source, REACHABLE_URL)
        await source.network.update_outbound(blocked)
    if policy_source != "ordinary":
        assert not await _reaches(source, REACHABLE_URL)
    created = await rt.checkpoints.create(
        source.id, names["archive"], options=boxlite.CheckpointOptions(kind="full")
    )
    assert created.kind == "full"
    checkpoint = await ready_checkpoint(rt.checkpoints, created.id)
    assert checkpoint.kind == "full"
    assert checkpoint.memory_size_bytes is not None and checkpoint.memory_size_bytes > 0
    listed = [item for item in await rt.checkpoints.list() if item.id == checkpoint.id]
    assert len(listed) == 1
    assert listed[0].name == names["archive"]
    assert listed[0].kind == "full"
    assert listed[0].state == "ready"
    assert listed[0].source_box_id == source.id

    await remove_box(rt, source.id, timeout=LIFECYCLE_TIMEOUT_SECONDS)
    retained = await rt.checkpoints.get(checkpoint.id)
    assert retained.state == "ready"
    assert retained.kind == "full"

    copy = await rt.create(
        boxlite.BoxOptions(checkpoint=checkpoint.id), name=names["copy"]
    )
    assert copy.id != source.id
    copy_info = await rt.get_info(copy.id)
    assert copy_info is not None
    assert copy_info.auto_stop == E2E_AUTO_STOP_SECONDS
    assert copy_info.auto_delete == E2E_AUTO_DELETE_SECONDS

    live_state = await shell(
        copy,
        f"""
        set -eu
        pid=$(cat /dev/shm/ckpt-live.pid)
        test "$pid" = '{pid}'
        kill -0 "$pid"
        test -d "/proc/$pid"
        tr '\\000' ' ' < "/proc/$pid/cmdline" | grep -F '{mem_marker}' >/dev/null
        mem=$(cat /dev/shm/ckpt-live)
        disk=$(cat /workspace/ckpt-disk.txt)
        kill "$pid" 2>/dev/null || true
        rm -f /dev/shm/ckpt-live /dev/shm/ckpt-live.pid
        printf '%s\n%s\n%s' "$CHECKPOINT_FULL_E2E" "$mem" "$disk"
        """,
    )
    assert live_state == f"{token}\n{mem_marker}\n{disk_marker}"
    assert (await shell(copy, "printf ok")).strip() == "ok"
    if policy_source != "ordinary":
        assert copy_info.network.outbound.deny_net == [REACHABLE_HOST]
        assert not await _reaches(copy, REACHABLE_URL)
        reopened = await rt.get(copy.id)
        await reopened.network.update_outbound(boxlite.OutboundNetworkSpec(deny_net=[]))
        assert await _reaches(copy, REACHABLE_URL)
