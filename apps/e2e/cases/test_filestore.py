"""Filestore volumes over the unified volume API — data that survives
stop/start, cross-box sharing, and lifecycle rules.

A Filestore volume is a Volume row like any other (volume.service): created
through `POST /volumes` with `storageBackend: "performance"` and an optional
`instance` naming the NFS instance that holds its data directory, mounted by
box volume references that carry only `managed_volume` — the same selector
form as bucket-backed volumes. The API resolves the instance address at
dispatch time from GCP Filestore, validates the name at volume create, and
hands the runner the resolved server and export inside the internal dispatch
DTO — the public request and the persisted row carry only the logical name.

Data semantics (volumes.go filestoreDataDir): a volume's data directory is
named by the volume id, so boxes sharing a volume share data, and a destroyed
box's data stays reachable by mounting the volume into a new box. Volume
removal this release tombstones the row (the NFS directory is left in place
for ops cleanup), and refuses while any live box still mounts it
(volume.service delete).

Raw REST rather than the SDK throughout, matching test_volumes' read-only
case: the Python SDK's volume dicts predate Filestore and reject unknown keys
(sdks/python/src/options.rs), and the wire shape used here
(`{"managed_volume": ...}`) is the volume-create + box-create flow
test_volumes already exercises for buckets — so the REST form is the honest
wire-level proof. Exec, stop and start still go through the SDK —
`rt.get(box_id)` hands back a full handle once the id is known.

How a runner-side failure reaches a REST caller: POST /boxes inserts a pending
box and the endpoint then waits up to 30s for STARTED
(boxlite-box.controller.ts:139); the failed CREATE_BOX job marks the box ERROR
carrying the runner's words (job-state-handler.service.ts), and the waiter
rejects with "Box state transition failed: <runner's error>" as HTTP 400. So
the create answer itself carries the failure — but the box row it inserted is
still there in ERROR state, and the case deletes it (a 4xx create is not proof
no box was created; same note as test_quota_enforcement's `_post_box`). A 2xx
is likewise more than acceptance: the endpoint answers only once the box
reached STARTED, so no separate wait is needed.

Filestore volumes skip the object-storage machinery entirely — creating one
succeeds on an API with no object storage configured, and `validateVolumes`
gets the full selector list (volume.service.ts) — so there is no 503
precondition here the way test_volumes has. The permission precondition is
real though: attaching any volume requires the key to hold volume permissions
(boxlite-box.controller.ts::assertCanAttachVolumes), and that 403 names a
skip, mirroring test_volumes.

The local Linux stack can use FILESTORE_LOCAL_MOCK=true with the standalone
Ganesha service (see apps/e2e/README.md). The runner still mounts real NFSv4.1.
"""

from __future__ import annotations

import asyncio
import json
import os
import stat
import time
import uuid
from pathlib import Path
from typing import Any

import pytest
from conftest import (
    DEFAULT_IMAGE,
    STAGE_IS_REMOTE,
    drain,
    e2e_box_name,
    wait_for_box_state,
    wait_until_unlisted,
    with_bounded_lifetime,
)
from e2e_auth import auth_context, request_json
from filestore import UNKNOWN_INSTANCE_MARKER, check_filestore_create

GUEST_PATH = "/filestore"

VOLUME_PERMISSION_MARKER = "Attaching a volume requires: read:volumes, write:volumes"


@pytest.fixture(scope="module")
def filestore_instance():
    """Create a probe volume and Box to verify instance lookup and runner mount."""
    candidate = os.environ.get("FILESTORE_E2E_INSTANCE")
    probe_volume_name = f"e2e-fs-probe-{uuid.uuid4().hex[:10]}"
    probe_box_name = None

    volume_id = None
    try:
        status, body = request_json(
            "POST",
            auth_context().v1("volumes"),
            with_bounded_lifetime(
                {
                    "name": probe_volume_name,
                    "storageBackend": "performance",
                    **({"instance": candidate} if candidate else {}),
                }
            ),
        )
        _skip_when_key_cannot_attach_volumes(status, body)
        if status in (200, 201) and body:
            volume_id = body.get("id")
        check_filestore_create(status, body, remote=STAGE_IS_REMOTE)
        candidate = body["instance"]

        # Even a refused POST can persist a Box in ERROR state.
        probe_box_name = f"e2e-fs-probe-box-{uuid.uuid4().hex[:10]}"
        status, body = _create_box_with_volume(volume_id, name=probe_box_name)
        _skip_when_key_cannot_attach_volumes(status, body)

        assert 200 <= status < 300, (
            f"filestore probe box create failed: HTTP {status}: {body}"
        )
    finally:
        _cleanup_probe(probe_box_name, volume_id)

    return candidate


def _boxes_path(suffix: str = "") -> str:
    return auth_context().v1(f"boxes{suffix}")


def _volumes_path(suffix: str = "") -> str:
    return auth_context().v1(f"volumes{suffix}")


def _create_filestore_volume(
    instance: str | None = None, name: str | None = None
) -> tuple[int, dict[str, Any] | None]:
    """POST a filestore volume: a Volume row whose data directory will live on
    the named NFS instance."""
    body: dict[str, Any] = {"storageBackend": "performance"}
    if instance is not None:
        body["instance"] = instance
    if name is not None:
        body["name"] = name
    return request_json("POST", _volumes_path(), with_bounded_lifetime(body))


def _create_box_with_volume(
    volume_selector: str, name: str | None = None
) -> tuple[int, dict[str, Any] | None]:
    """POST a box mounting the volume by selector — the same `managed_volume`
    form a bucket-backed volume uses."""
    body: dict[str, Any] = {
        "image": DEFAULT_IMAGE,
        "volumes": [{"managed_volume": volume_selector, "guest_path": GUEST_PATH}],
    }
    if name is not None:
        body["name"] = name
    return request_json("POST", _boxes_path(), with_bounded_lifetime(body), timeout=60)


def _skip_when_key_cannot_attach_volumes(status: int, body: Any) -> None:
    """Skip only the API's explicit volume-permission refusal."""
    body_str = json.dumps(body) if body else ""
    if status == 403 and VOLUME_PERMISSION_MARKER in body_str:
        pytest.skip(
            "API key lacks volume attach permissions (READ_VOLUMES, WRITE_VOLUMES)"
        )


def _delete_box_by_name(name: str) -> None:
    """Remove a Box returned by either a successful or a refused create."""
    status, body = request_json("DELETE", _boxes_path(f"/{name}?force=true"))
    assert 200 <= status < 300 or status == 404, (
        f"DELETE box {name} failed: HTTP {status}: {body}"
    )


def _delete_volume_by_id(volume_id: str, force: bool = False) -> None:
    suffix = f"/{volume_id}" + ("?force=true" if force else "")
    status, body = request_json("DELETE", _volumes_path(suffix))
    assert 200 <= status < 300 or status == 404, (
        f"DELETE volume {volume_id} failed: HTTP {status}: {body}"
    )


def _cleanup_probe(box_name: str | None, volume_id: str | None) -> None:
    errors = []
    if box_name:
        try:
            _delete_box_by_name(box_name)
        except Exception as exc:
            errors.append(f"box {box_name}: {exc}")
    if volume_id:
        try:
            _delete_volume_by_id(volume_id, force=True)
        except Exception as exc:
            errors.append(f"volume {volume_id}: {exc}")
    if errors:
        raise AssertionError("Filestore cleanup failed: " + "; ".join(errors))


async def _cleanup_resources(
    rt,
    *,
    box_ids: list[str] | None = None,
    box_names: list[str] | None = None,
    volume_id: str | None = None,
) -> None:
    errors = []
    for box_id in box_ids or []:
        try:
            await rt.remove(box_id, force=True)
        except Exception as exc:
            errors.append(f"box {box_id}: {exc}")
    for name in box_names or []:
        try:
            _delete_box_by_name(name)
        except Exception as exc:
            errors.append(f"box {name}: {exc}")
    if volume_id:
        try:
            _delete_volume_by_id(volume_id, force=True)
        except Exception as exc:
            errors.append(f"volume {volume_id}: {exc}")
    if errors:
        raise AssertionError("Filestore cleanup failed: " + "; ".join(errors))


def _wait_for_volume_deleted(volume_id: str, timeout: float = 60) -> None:
    deadline = time.monotonic() + timeout
    last_state = "not observed"
    while True:
        status, body = request_json("GET", _volumes_path(f"/{volume_id}"))
        assert status == 200 and body is not None, (
            f"GET volume {volume_id} while waiting for deletion failed: HTTP {status}: {body}"
        )
        last_state = body.get("state")
        if last_state == "deleted":
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(1, remaining))
    raise AssertionError(
        f"volume {volume_id} did not reach deleted within {timeout}s; last state: {last_state}"
    )


async def _exec_ok(box, script: str) -> str:
    async def collect():
        ex = await box.exec("sh", ["-c", script], None)
        out, err = await drain(ex)
        rc = await ex.wait()
        return out, err, rc

    try:
        out, err, rc = await asyncio.wait_for(collect(), timeout=60)
    except TimeoutError as exc:
        raise AssertionError(f"{script!r} timed out after 60s") from exc
    assert rc.exit_code == 0, f"{script!r} failed ({rc.exit_code}): {err!r}"
    return out


@pytest.mark.asyncio
async def test_create_with_unregistered_instance_fails_loudly(filestore_instance):
    """A volume create naming an instance outside the API configuration fails loudly.

    The configuration is deployment-side env config an API caller cannot
    inspect, so the only honest outcomes are an accepted name or a refusal
    that names the instance. A create that swallowed the unknown name —
    accepting the row and deferring the failure to box create — would leave
    the caller believing the volume is backed by storage it is not.

    Behind the module gate: on a deployment without a configured instance the
    whole file skips, so this case only runs where an instance was proven to
    exist.
    """
    instance = f"e2e-no-such-instance-{uuid.uuid4().hex[:8]}"
    volume_name = f"e2e-fs-bad-{uuid.uuid4().hex[:10]}"

    volume_id = None
    try:
        status, body = _create_filestore_volume(instance, name=volume_name)
        volume_id = body.get("id") if body else None
        body_str = json.dumps(body) if body else ""
        assert 400 <= status < 500, (
            f"an unknown Filestore instance must fail the volume create with 4xx, "
            f"got HTTP {status}: {body_str}"
        )
        assert UNKNOWN_INSTANCE_MARKER in body_str, (
            f"the refusal must carry the API's words ({UNKNOWN_INSTANCE_MARKER!r}), "
            f"got HTTP {status}: {body_str}"
        )
    finally:
        if volume_id:
            _delete_volume_by_id(volume_id, force=True)


@pytest.mark.asyncio
async def test_filestore_volume_data_survives_stop_start(rt, filestore_instance):
    """Bytes written through a filestore volume survive stop → start.

    The mount is real NFS on the runner, bind-mounted into the box; stop
    unbinds but keeps the data directory, and start rebuilds the mount from
    the metadata saved at create time (volumes.go), so the same volume derives
    the same data directory. That is what separates a volume from the box's
    own disk, and it had no coverage outside the runner's own tests.
    """
    volume_name = f"e2e-fs-keep-{uuid.uuid4().hex[:10]}"
    box_name = f"e2e-fs-keep-box-{uuid.uuid4().hex[:10]}"
    volume_id = None
    box_id = None

    try:
        status, body = _create_filestore_volume(filestore_instance, name=volume_name)
        volume_id = body.get("id") if body else None
        assert 200 <= status < 300, f"filestore volume create failed: HTTP {status}: {body}"
        assert volume_id, f"volume create response has no id: {body}"
        status, body = _create_box_with_volume(volume_name, name=box_name)
        box_id = body.get("box_id") if body else None
        assert 200 <= status < 300, f"filestore box create failed: HTTP {status}: {body}"
        assert box_id, f"create response has no box_id: {body}"
        # The create's 2xx already means STARTED (the endpoint waits for it), so
        # the handle is usable for exec right away.
        box = await rt.get(box_id)
        assert box is not None, f"box {box_id} missing right after create"

        payload = f"filestore-e2e-{uuid.uuid4().hex[:8]}"
        await _exec_ok(box, f"printf %s {payload} > {GUEST_PATH}/probe.txt")

        await box.stop()
        await wait_for_box_state(rt, box_id, "stopped")
        await box.start()
        await wait_for_box_state(rt, box_id, "running")
        # A freshly started box gets the same short grace before its first
        # exec as in test_lifecycle_comprehensive; mirror it rather than race it.
        await asyncio.sleep(2)

        out = await _exec_ok(box, f"cat {GUEST_PATH}/probe.txt")
        assert out.strip() == payload, (
            f"filestore content did not survive stop/start: {out!r}"
        )
    finally:
        await _cleanup_resources(
            rt,
            box_ids=[box_id] if box_id else [],
            box_names=[] if box_id else [box_name],
            volume_id=volume_id,
        )


LOCAL_MOUNT = Path('/tmp/boxlite-filestore-local-ganesha')


def _runner_mount_id() -> str | None:
    mounts = Path('/proc/self/mountinfo').read_text().splitlines()
    assert mounts, 'empty mount table'
    entries = [line for line in mounts if line.split()[4] == str(LOCAL_MOUNT)]
    if not entries:
        return None
    assert len(entries) == 1, entries
    mount, filesystem = entries[0].split(' - ')
    kind, source, options = filesystem.split()
    assert (kind, source) == ('nfs4', '127.0.0.1:/boxlite'), filesystem
    assert {'vers=4.1', 'hard'} <= set(options.split(',')), options
    return mount.split()[0]


@pytest.mark.asyncio
async def test_filestore_volume_shares_data_across_boxes(rt, filestore_instance):
    """Two boxes mounting the same volume see the same bytes.

    The data directory is named by the volume id (filestoreDataDir), so the
    second box's mount lands in the first box's directory. This is the
    bucket-alignment contract — a destroyed box's data stays reachable by
    mounting the volume into a new box — and it had no coverage anywhere.
    """
    volume_name = f"e2e-fs-share-{uuid.uuid4().hex[:10]}"
    box1_name = f"e2e-fs-share-a-{uuid.uuid4().hex[:8]}"
    box2_name = f"e2e-fs-share-b-{uuid.uuid4().hex[:8]}"
    volume_id = None
    box1_id = None
    box2_id = None
    verify_reclaim = (
        not STAGE_IS_REMOTE and os.getenv("FILESTORE_LOCAL_MOCK") == "true"
        and os.getenv("VOLUME_CLEANUP_DRY_RUN") == "false"
    )

    try:
        status, body = _create_filestore_volume(filestore_instance, name=volume_name)
        volume_id = body.get("id") if body else None
        assert 200 <= status < 300, f"filestore volume create failed: HTTP {status}: {body}"
        assert volume_id, f"volume create response has no id: {body}"

        status, body = _create_box_with_volume(volume_id, name=box1_name)
        box1_id = body.get("box_id") if body else None
        assert 200 <= status < 300, f"box1 create failed: HTTP {status}: {body}"
        assert box1_id, f"box1 create response has no box_id: {body}"
        box1 = await rt.get(box1_id)
        if verify_reclaim:
            mount_id = _runner_mount_id()
            assert mount_id, "Runner did not mount the local export"
            data = (LOCAL_MOUNT / volume_id).stat()
            assert stat.S_ISDIR(data.st_mode) and stat.S_IMODE(data.st_mode) == 0o777
            assert os.statvfs(LOCAL_MOUNT).f_fsid != os.statvfs(LOCAL_MOUNT.parent).f_fsid

        payload = f"shared-e2e-{uuid.uuid4().hex[:8]}"
        await _exec_ok(box1, f"printf %s {payload} > {GUEST_PATH}/shared.txt")

        status, body = _create_box_with_volume(volume_name, name=box2_name)
        box2_id = body.get("box_id") if body else None
        assert 200 <= status < 300, f"box2 create failed: HTTP {status}: {body}"
        assert box2_id, f"box2 create response has no box_id: {body}"
        box2 = await rt.get(box2_id)
        if verify_reclaim:
            assert _runner_mount_id() == mount_id, "second Box replaced the mount"

        out = await _exec_ok(box2, f"cat {GUEST_PATH}/shared.txt")
        assert out.strip() == payload, (
            f"box2 must see box1's bytes through the shared volume: {out!r}"
        )

        # A destroyed box's data stays reachable: destroy box1, box2 still
        # reads what box1 wrote.
        await rt.remove(box1_id, force=True)
        leaked = await wait_until_unlisted(rt, [box1_id])
        assert not leaked, f"box1 was not destroyed before the readback: {leaked}"
        box1_id = None
        box1_name = None
        out = await _exec_ok(box2, f"cat {GUEST_PATH}/shared.txt")
        assert out.strip() == payload, f"data must survive box1's destroy: {out!r}"
        status, body = request_json("DELETE", _volumes_path(f"/{volume_id}"))
        assert status == 409, f"box2 still holds the volume: {status}: {body}"
        out = await _exec_ok(
            box2, f"cd {GUEST_PATH} && printf more >> shared.txt && cat shared.txt"
        )
        assert out.strip() == payload + "more"
        if verify_reclaim:
            # Cleanup runs on destroy, not on a timer. Let the throttle expire first.
            assert os.environ["VOLUME_CLEANUP_INTERVAL"] == "10s"
            await asyncio.sleep(10)
            assert _runner_mount_id() == mount_id, "mount lost while box2 was live"
            await rt.remove(box2_id, force=True)
            assert not await wait_until_unlisted(rt, [box2_id])
            box2_id = box2_name = None
            assert _runner_mount_id() is None, "Runner left an orphaned NFS mount"
    finally:
        await _cleanup_resources(
            rt,
            box_ids=[box_id for box_id in (box1_id, box2_id) if box_id],
            box_names=[
                name
                for box_id, name in ((box1_id, box1_name), (box2_id, box2_name))
                if not box_id and name
            ],
            volume_id=volume_id,
        )


@pytest.mark.asyncio
async def test_filestore_same_name_gets_fresh_data(rt, filestore_instance):
    """A tombstone releases the name, not the old NFS data directory."""
    name = f"e2e-fs-reuse-{uuid.uuid4().hex[:10]}"
    old_id = None
    for generation in ("old", "new"):
        box_name = e2e_box_name()
        status, volume = _create_filestore_volume(filestore_instance, name=name)
        assert status in (200, 201) and volume and volume.get("id"), volume
        volume_id = volume["id"]
        try:
            assert volume_id != old_id
            status, body = _create_box_with_volume(name, name=box_name)
            assert status in (200, 201) and body and body.get("box_id"), body
            box = await rt.get(body["box_id"])
            out = await _exec_ok(
                box,
                f"cd {GUEST_PATH} && test ! -e marker && "
                f"echo {generation} > marker && cat marker",
            )
            assert out.strip() == generation
        finally:
            await _cleanup_resources(rt, box_names=[box_name], volume_id=volume_id)
        if generation == "old":
            await asyncio.to_thread(_wait_for_volume_deleted, volume_id)
            old_id = volume_id


@pytest.mark.asyncio
async def test_filestore_volume_lifecycle_rules(rt, filestore_instance):
    """Volume removal follows the same rules as bucket volumes: in-use refusal,
    removal once free.

    volume.service delete refuses while any non-destroyed box's volumes JSON
    carries the volume id, and tombstones the row once free (the NFS data
    directory is left in place for ops cleanup this release — documented in
    apps/runner/README.md). Force-deleting a missing volume is accepted.
    """
    volume_name = f"e2e-fs-del-{uuid.uuid4().hex[:10]}"
    box_name = f"e2e-fs-del-box-{uuid.uuid4().hex[:10]}"
    volume_id = None
    box_id = None

    try:
        status, body = _create_filestore_volume(filestore_instance, name=volume_name)
        volume_id = body.get("id") if body else None
        assert 200 <= status < 300, f"filestore volume create failed: HTTP {status}: {body}"
        assert volume_id, f"volume create response has no id: {body}"

        # In-use refusal: the delete arrives while a box mounts the volume.
        status, body = _create_box_with_volume(volume_id, name=box_name)
        box_id = body.get("box_id") if body else None
        assert 200 <= status < 300, f"box create failed: HTTP {status}: {body}"
        assert box_id, f"box create response has no box_id: {body}"

        status, body = request_json("DELETE", _volumes_path(f"/{volume_id}"))
        assert status == 409, (
            f"deleting a volume a live box mounts must be refused with 409, "
            f"got HTTP {status}: {body}"
        )

        # Free, then removed: destroy the box, delete succeeds.
        await rt.remove(box_id, force=True)
        leaked = await wait_until_unlisted(rt, [box_id])
        assert not leaked, f"box was not destroyed before volume deletion: {leaked}"
        box_id = None
        box_name = None

        status, body = request_json("DELETE", _volumes_path(f"/{volume_id}"))
        assert status == 204, (
            f"deleting a free volume must answer 204, got HTTP {status}: {body}"
        )
        await asyncio.to_thread(_wait_for_volume_deleted, volume_id)

        status, body = request_json("GET", _volumes_path())
        assert status == 200 and isinstance(body, dict), (
            f"listing volumes after deletion failed: HTTP {status}: {body}"
        )
        assert isinstance(body.get("volumes"), list), body
        assert volume_id not in {volume["id"] for volume in body["volumes"]}, (
            f"deleted volume {volume_id} remains in the default list"
        )

        # A second delete with force is accepted as already-deleted.
        status, body = request_json("DELETE", _volumes_path(f"/{volume_id}?force=true"))
        assert status == 204, (
            f"force-deleting an already-deleted volume must answer 204, got HTTP {status}: {body}"
        )
    finally:
        await _cleanup_resources(
            rt,
            box_ids=[box_id] if box_id else [],
            box_names=[] if box_id or box_name is None else [box_name],
            volume_id=volume_id,
        )
