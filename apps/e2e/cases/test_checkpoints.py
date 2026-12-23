"""Real REST/API/runner/VM checkpoint acceptance; requires configured storage.

The baseline case requires checkpoint support. Placement and upgrade cases use explicit fixtures.
This case uses checkpoint storage and multiple guest lifecycles, so it is
deliberately outside smoke tests.
"""

from __future__ import annotations

import asyncio
import json
import os
import time
import uuid
from urllib.parse import urlsplit, urlunsplit

import pytest
import pytest_asyncio
from box_cleanup import remove_box
from conftest import E2E_AUTO_DELETE_SECONDS, E2E_AUTO_STOP_SECONDS, drain
from e2e_auth import request_json

import boxlite

LIFECYCLE_TIMEOUT_SECONDS = 30
GUEST_HOST_IP = "192.168.127.254"
_MANAGED_VOLUME_CHECKPOINT_ERROR = "Checkpoints with volumes or secrets are not supported"
_GUEST_NETWORK_HEALTH_PROBE = """
import json
import sys
import time
import urllib.request

url = sys.argv[1]
with open("/sys/class/net/eth0/flags", encoding="ascii") as handle:
    flags = int(handle.read().strip(), 16)
assert flags & 0x1, f"eth0 is not UP (flags={hex(flags)})"

has_default = False
with open("/proc/net/route", encoding="ascii") as handle:
    next(handle, None)
    for line in handle:
        parts = line.split()
        if (
            len(parts) >= 8
            and parts[0] == "eth0"
            and parts[1] == "00000000"
            and parts[2] != "00000000"
            and parts[7] == "00000000"
            and (int(parts[3], 16) & 0x1)
        ):
            has_default = True
            break
assert has_default, "eth0 has no default route in /proc/net/route"

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
last_error = None
deadline = time.monotonic() + 10.0
while time.monotonic() < deadline:
    try:
        with opener.open(url, timeout=5) as response:
            body = json.loads(response.read().decode("utf-8"))
            assert response.status == 200, f"unexpected status {response.status} from {url}"
            assert body.get("status") == "ok", f"unexpected health body from {url}: {body!r}"
            print(json.dumps({"status": response.status, "health": body.get("status")}))
            sys.exit(0)
    except Exception as error:
        last_error = error
        time.sleep(0.5)
raise AssertionError(f"failed to reach {url} from guest via gvproxy: {last_error}")
""".strip()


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
    assert copy_info.auto_stop == E2E_AUTO_STOP_SECONDS
    assert copy_info.auto_delete == E2E_AUTO_DELETE_SECONDS
    read_captured = (
        "printf '%s\n%s\n' \"$CHECKPOINT_E2E\" \"$BOXLITE_BOX_ID\"; "
        "cat /workspace/checkpoint-e2e.txt"
    )
    assert await shell(copy, read_captured) == f"{marker}\n{copy.id}\n{marker}"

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


async def assert_runner_has_capability(runner_id, capability):
    status, runners = await asyncio.to_thread(request_json, "GET", "/admin/runners")
    if status in {401, 403}:
        return
    assert status == 200 and isinstance(runners, list), (
        f"GET /admin/runners failed with HTTP {status}"
    )
    match = next(
        (row for row in runners if isinstance(row, dict) and row.get("id") == runner_id),
        None,
    )
    assert match is not None, f"Runner {runner_id} missing from GET /admin/runners"
    if "capabilities" not in match:
        # Current AdminRunnerDto/RunnerDto omits capabilities; server-side scheduling,
        # export, and restore still enforce requiredCapability='memory_checkpoint'.
        return
    capabilities = match.get("capabilities") or []
    assert capability in capabilities, (
        f"Runner {runner_id} missing capability {capability!r}: {capabilities}"
    )


async def _require_memory_checkpoints():
    status, config = await asyncio.to_thread(request_json, "GET", "/v1/config")
    capabilities = (config or {}).get("capabilities", {}) if status == 200 else {}
    assert (
        status == 200 and capabilities.get("checkpoints_enabled") is True
    ), "Deploy this branch's API/runner and configure checkpoint storage before running this case"
    memory_enabled = capabilities.get("memory_checkpoints_enabled") is True
    if not memory_enabled:
        if os.getenv("BOXLITE_E2E_REQUIRE_MEMORY_CHECKPOINTS") == "1":
            assert memory_enabled, (
                "memory_checkpoints_enabled must be true when "
                "BOXLITE_E2E_REQUIRE_MEMORY_CHECKPOINTS=1"
            )
        pytest.skip("memory_checkpoints_enabled is false on GET /v1/config")


def _guest_api_health_url(api_url: str) -> str:
    parsed = urlsplit(api_url)
    assert parsed.hostname, f"E2E API URL has no hostname: {api_url!r}"
    scheme = parsed.scheme or "http"
    if parsed.hostname.lower() in {"127.0.0.1", "localhost", "::1"}:
        netloc = f"{GUEST_HOST_IP}:{parsed.port}" if parsed.port is not None else GUEST_HOST_IP
    else:
        netloc = parsed.netloc
    path = f"{parsed.path.rstrip('/')}/health"
    return urlunsplit((scheme, netloc, path, "", ""))


async def _assert_guest_network_and_health(box, health_url: str):
    execution = await box.exec("python3", ["-c", _GUEST_NETWORK_HEALTH_PROBE, health_url])
    stdout, stderr = await drain(execution)
    result = await asyncio.wait_for(execution.wait(), timeout=30)
    assert result.exit_code == 0, (result.exit_code, stdout, stderr)
    return json.loads(stdout.strip())


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(300)
async def test_full_memory_checkpoint_survives_source_deletion_and_restores_live_state(
    rt, image, checkpoint_resources
):
    await _require_memory_checkpoints()

    names, owned = checkpoint_resources
    owned.update(names.values())
    marker = uuid.uuid4().hex
    ram_marker = f"ram-{uuid.uuid4().hex}"
    post_restore_marker = f"post-{uuid.uuid4().hex}"
    source = await rt.create(
        boxlite.BoxOptions(
            image=image, cpus=1, memory_mib=512,
            env=[("CHECKPOINT_E2E", marker)],
        ),
        name=names["source"],
    )
    source_runner, _ = await placement(source)
    await assert_runner_has_capability(source_runner, "memory_checkpoint")

    setup = (
        "set -eu; "
        "awk '$2 == \"/dev/shm\" && $3 == \"tmpfs\" { ok=1 } END { exit !ok }' /proc/mounts; "
        "mkdir -p /workspace; "
        "printf '%s' \"$CHECKPOINT_E2E\" > /workspace/full-checkpoint-disk.txt; sync; "
        f"printf '%s' '{ram_marker}' > /dev/shm/full-checkpoint-ram.txt; "
        "nohup sh -c 'i=0; while true; do "
        "i=$((i+1)); echo \"$i\" > /dev/shm/full-checkpoint-tick.txt.tmp && "
        "mv /dev/shm/full-checkpoint-tick.txt.tmp /dev/shm/full-checkpoint-tick.txt; "
        "sleep 0.2; done' </dev/null >/dev/null 2>&1 & echo $!"
    )
    pid = int((await shell(source, setup)).strip())
    wait_tick = (
        "i=0; while [ \"$i\" -lt 50 ]; do "
        "if [ -s /dev/shm/full-checkpoint-tick.txt ]; then "
        "tick=$(cat /dev/shm/full-checkpoint-tick.txt); "
        "if [ \"$tick\" -ge 2 ]; then printf '%s' \"$tick\"; exit 0; fi; "
        "fi; i=$((i+1)); sleep 0.1; done; exit 1"
    )
    pre_tick = int((await shell(source, wait_tick)).strip())
    assert pre_tick >= 2
    await shell(source, f"kill -0 {pid}")

    # Full memory checkpoints capture running guests directly without stopping them.
    checkpoint = await rt.checkpoints.create(
        source.id, names["archive"], options=boxlite.CheckpointOptions(kind="full")
    )
    checkpoint = await ready_checkpoint(rt.checkpoints, checkpoint.id)
    assert checkpoint.kind == "full"
    assert checkpoint.state == "ready"
    assert checkpoint.size_bytes > 0
    listed = [item for item in await rt.checkpoints.list() if item.id == checkpoint.id]
    assert len(listed) == 1

    # Tamper both disk and RAM on the live source to prove immutable snapshot isolation.
    await shell(
        source,
        "printf changed-after-capture > /workspace/full-checkpoint-disk.txt && sync && "
        "printf changed-after-capture > /dev/shm/full-checkpoint-ram.txt",
    )
    await remove_box(rt, source.id)
    assert (await rt.checkpoints.get(checkpoint.id)).state == "ready"

    copy = await rt.create(
        boxlite.BoxOptions(checkpoint=checkpoint.id), name=names["copy"]
    )
    assert copy.id != source.id
    copy_info = await rt.get_info(copy.id)
    assert copy_info is not None
    assert copy_info.auto_stop == E2E_AUTO_STOP_SECONDS
    assert copy_info.auto_delete == E2E_AUTO_DELETE_SECONDS
    copy_runner, _ = await placement(copy)
    await assert_runner_has_capability(copy_runner, "memory_checkpoint")

    # Full memory restore skips ContainerRootfsTask and GuestInitTask and resumes
    # guest RAM directly, so exec retains the captured Container.env (including
    # the source BOXLITE_BOX_ID) rather than cold-init manifest rewrites.
    read_captured = (
        "printf '%s\\n%s\\n%s\\n%s' "
        "\"$CHECKPOINT_E2E\" \"$BOXLITE_BOX_ID\" "
        "\"$(cat /workspace/full-checkpoint-disk.txt)\" "
        "\"$(cat /dev/shm/full-checkpoint-ram.txt)\""
    )
    assert await shell(copy, read_captured) == (
        f"{marker}\n{source.id}\n{marker}\n{ram_marker}"
    )

    await shell(copy, f"kill -0 {pid}")
    # Sample a post-restore baseline so advancement proves the process keeps ticking after resume.
    restored_tick = int((await shell(copy, "cat /dev/shm/full-checkpoint-tick.txt")).strip())
    assert restored_tick >= pre_tick
    advance_tick = (
        "i=0; while [ \"$i\" -lt 50 ]; do "
        "tick=$(cat /dev/shm/full-checkpoint-tick.txt); "
        f"if [ \"$tick\" -gt {restored_tick} ]; then printf '%s' \"$tick\"; exit 0; fi; "
        "i=$((i+1)); sleep 0.1; done; exit 1"
    )
    assert int((await shell(copy, advance_tick)).strip()) > restored_tick

    # Verify virtio-blk remains writable after live memory restore and persists
    # both captured and newly written files once the checkpoint archive is deleted.
    assert await shell(
        copy,
        f"printf '%s' '{post_restore_marker}' > /workspace/full-checkpoint-disk-after.txt && "
        "sync && cat /workspace/full-checkpoint-disk-after.txt",
    ) == post_restore_marker

    await rt.checkpoints.remove(checkpoint.id)
    with pytest.raises(boxlite.NotFoundError):
        await rt.checkpoints.get(checkpoint.id)
    assert await shell(
        copy,
        f"kill -0 {pid} && printf '%s\\n%s\\n%s' "
        "\"$(cat /workspace/full-checkpoint-disk.txt)\" "
        "\"$(cat /workspace/full-checkpoint-disk-after.txt)\" "
        "\"$(cat /dev/shm/full-checkpoint-ram.txt)\"",
    ) == f"{marker}\n{post_restore_marker}\n{ram_marker}"


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(300)
async def test_full_memory_checkpoint_restores_network_after_source_deletion(
    rt, image, e2e_auth, checkpoint_resources
):
    await _require_memory_checkpoints()

    health_url = _guest_api_health_url(e2e_auth.url)
    names, owned = checkpoint_resources
    owned.update(names.values())
    ram_marker = f"net-ram-{uuid.uuid4().hex}"
    source = await rt.create(
        boxlite.BoxOptions(
            image=image,
            cpus=1,
            memory_mib=512,
            network=boxlite.NetworkSpec(
                outbound=boxlite.OutboundNetworkSpec(mode="enabled")
            ),
        ),
        name=names["source"],
    )
    source_runner, _ = await placement(source)
    await assert_runner_has_capability(source_runner, "memory_checkpoint")
    assert await shell(
        source,
        "set -eu; "
        "awk '$2 == \"/dev/shm\" && $3 == \"tmpfs\" { ok=1 } END { exit !ok }' /proc/mounts; "
        f"printf '%s' '{ram_marker}' > /dev/shm/full-checkpoint-net-ram.txt; "
        "cat /dev/shm/full-checkpoint-net-ram.txt",
    ) == ram_marker
    assert await _assert_guest_network_and_health(source, health_url) == {
        "status": 200,
        "health": "ok",
    }

    checkpoint = await rt.checkpoints.create(
        source.id, names["archive"], options=boxlite.CheckpointOptions(kind="full")
    )
    checkpoint = await ready_checkpoint(rt.checkpoints, checkpoint.id)
    assert checkpoint.kind == "full"
    assert checkpoint.state == "ready"
    assert checkpoint.size_bytes > 0

    await remove_box(rt, source.id, timeout=LIFECYCLE_TIMEOUT_SECONDS)
    assert (await rt.checkpoints.get(checkpoint.id)).state == "ready"

    copy = await rt.create(
        boxlite.BoxOptions(checkpoint=checkpoint.id), name=names["copy"]
    )
    assert copy.id != source.id
    copy_runner, _ = await placement(copy)
    await assert_runner_has_capability(copy_runner, "memory_checkpoint")
    assert await shell(copy, "cat /dev/shm/full-checkpoint-net-ram.txt") == ram_marker
    assert await _assert_guest_network_and_health(copy, health_url) == {
        "status": 200,
        "health": "ok",
    }


@pytest.mark.e2e
@pytest.mark.asyncio
@pytest.mark.timeout(180)
async def test_full_memory_checkpoint_rejects_managed_volume(
    rt, image, e2e_auth, checkpoint_resources
):
    await _require_memory_checkpoints()

    volumes_path = e2e_auth.v1("volumes")
    volume_name = f"e2e-ckpt-vol-{uuid.uuid4().hex[:12]}"
    status, body = await asyncio.to_thread(
        request_json, "POST", volumes_path, {"name": volume_name}
    )
    if status == 403:
        pytest.skip("API key lacks volume permissions (WRITE_VOLUMES)")
    if status == 503:
        pytest.skip("stage has no object storage configured for volumes")
    assert status in (200, 201) and body and body.get("id"), (
        f"volume create returned {status}: {body}"
    )
    volume_id = body["id"]

    names, owned = checkpoint_resources
    owned.update((names["source"], names["archive"]))
    try:
        source = await rt.create(
            boxlite.BoxOptions(
                image=image,
                cpus=1,
                memory_mib=512,
                volumes=[
                    {
                        "managed_volume": volume_id,
                        "guest_path": "/mnt/e2e-volume",
                        "read_only": False,
                    }
                ],
            ),
            name=names["source"],
        )
        source_runner, _ = await placement(source)
        await assert_runner_has_capability(source_runner, "memory_checkpoint")
        await shell(
            source,
            "test -d /mnt/e2e-volume && "
            "awk '$5 == \"/mnt/e2e-volume\" { found=1 } END { exit !found }' /proc/self/mountinfo",
        )

        with pytest.raises(boxlite.InvalidArgumentError) as exc_info:
            await rt.checkpoints.create(
                source.id,
                names["archive"],
                options=boxlite.CheckpointOptions(kind="full"),
            )
        assert _MANAGED_VOLUME_CHECKPOINT_ERROR in str(exc_info.value)
        assert all(item.name != names["archive"] for item in await rt.checkpoints.list())
    finally:
        cleanup_errors = []
        try:
            await remove_box(rt, names["source"], timeout=LIFECYCLE_TIMEOUT_SECONDS)
        except Exception as error:
            cleanup_errors.append(f"{names['source']}: {error}")
        try:
            deleted, detail = await asyncio.to_thread(
                request_json, "DELETE", f"{volumes_path}/{volume_id}?force=true"
            )
            if deleted not in (200, 202, 204, 404):
                cleanup_errors.append(f"volume {volume_id}: {deleted}: {detail}")
        except Exception as error:
            cleanup_errors.append(f"volume {volume_id}: {error}")
        assert not cleanup_errors, "Managed volume checkpoint cleanup failed: " + "; ".join(
            cleanup_errors
        )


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
