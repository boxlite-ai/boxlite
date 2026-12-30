"""Managed object-storage and Filestore volumes over REST and a real guest VM.

The base cases cover volume CRUD and data that outlives a Box. The mount-option
cases cover the cloud behavior that cannot be safely inferred from mocked DTOs:
whole-volume read-only, subpath selection, RW auto-create, RO fail-closed,
sibling isolation, per-Box RO/RW sharing, and stop/start persistence.

Mount cases exercise both backends independently. An unavailable cloud backend
does not suppress tests for the other one.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import uuid
from contextlib import asynccontextmanager, contextmanager

import pytest
from conftest import (
    DEFAULT_IMAGE,
    STAGE_IS_REMOTE,
    drain,
    e2e_box_name,
    wait_for_box_state,
    with_bounded_lifetime,
)
from e2e_auth import auth_context, request_json
from filestore import check_filestore_create
from native_vmm import skip_unless_native_vmm

import boxlite

GUEST_PATH = "/mnt/e2e-volume"
mount_backends = pytest.mark.parametrize(
    "managed_volume", ["object_storage", "filestore"], indirect=True
)
filestore_only = pytest.mark.parametrize("managed_volume", ["filestore"], indirect=True)


def _volume_path(suffix: str = "") -> str:
    return auth_context().v1(f"volumes{suffix}")


async def _exec_ok(box, script: str) -> str:
    ex = await box.exec("sh", ["-c", script], None)
    out, err = await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=60)
    assert rc.exit_code == 0, f"{script!r} failed ({rc.exit_code}): {err!r}"
    return out


@pytest.fixture
def managed_volume(request):
    with _new_volume(filestore=request.param == "filestore") as volume:
        yield volume


@contextmanager
def _new_volume(*, filestore: bool, instance: str | None = None):
    """One volume per test, removed on teardown.

    Raw REST rather than the SDK: a 403 and a 503 have to be told apart from a
    real failure, and the HTTP status is the only place that distinction is
    unambiguous.
    """
    name = f"e2e-vol-{uuid.uuid4().hex[:8]}"
    payload = {"name": name}
    if filestore:
        payload["storageBackend"] = "performance"
        instance = instance or os.environ.get("FILESTORE_E2E_INSTANCE")
        if instance:
            payload["instance"] = instance
    status, body = request_json("POST", _volume_path(), payload)
    if status == 403 and not (
        filestore and os.getenv("FILESTORE_LOCAL_MOCK", "").strip() == "true"
    ):
        pytest.skip("API key lacks volume permissions (WRITE_VOLUMES)")
    if not filestore and status == 503:
        pytest.skip("stage has no object storage configured for volumes")
    try:
        if filestore:
            check_filestore_create(status, body, remote=STAGE_IS_REMOTE)
        assert status in (200, 201) and body and body.get("id"), (
            f"volume create returned {status}: {body}"
        )
        yield body
    finally:
        if status in (200, 201) and body and body.get("id"):
            deleted, detail = request_json(
                "DELETE", _volume_path(f"/{body['id']}?force=true")
            )
            assert deleted in (200, 202, 204, 404), (
                f"volume cleanup: {deleted}: {detail}"
            )


@pytest.mark.asyncio
@mount_backends
async def test_volume_is_listed_and_fetchable_through_the_sdk(rt, managed_volume):
    volume_id = managed_volume["id"]

    infos = await rt.volumes.list()
    assert volume_id in {info.id for info in infos}, (
        f"created volume {volume_id} missing from {[i.id for i in infos]}"
    )

    info = await rt.volumes.get(volume_id)
    assert info.name == managed_volume["name"], (
        f"name changed between create and get: {info.name!r} vs {managed_volume['name']!r}"
    )


async def _exec_failed(box, script: str) -> tuple[int, str, str]:
    """Run one command and return its result without treating failure as success."""
    ex = await box.exec("sh", ["-c", script], None)
    out, err = await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=60)
    return rc.exit_code, out, err


async def _remove_box_by_name(name: str) -> None:
    """Delete a raw REST box, tolerating a box that never became visible.

    A mount can fail after the API persists the Box and dispatches it to a
    runner. Clean up by name even when creation returns HTTP 400.
    """
    path = auth_context().v1(f"boxes/{name}?force=true")
    for _ in range(3):
        status, _body = await asyncio.to_thread(request_json, "DELETE", path)
        if status in (200, 202, 204, 404):
            return
        await asyncio.sleep(0.5)
    raise AssertionError(f"failed to delete raw e2e box {name}")


@asynccontextmanager
async def _mounted_box(rt, *, mounts: list[dict]):
    """Create through the public mounts request and yield an exec handle.

    The Python SDK intentionally exposes the legacy managed-volume vocabulary,
    not the REST `mounts` shape. Raw REST exercises the public contract;
    `rt.get(name)` reattaches to the same API-owned Box for guest assertions.
    Cleanup runs when the context exits, including after a failed assertion.
    """
    name = e2e_box_name()
    body = with_bounded_lifetime(
        {
            "image": DEFAULT_IMAGE,
            "name": name,
            "mounts": mounts,
        }
    )
    try:
        status, response = await asyncio.to_thread(
            request_json,
            "POST",
            auth_context().v1("boxes"),
            body,
            timeout=60,
        )
        if status not in (200, 201):
            raise AssertionError(f"mount create returned HTTP {status}: {response}")

        box = await rt.get(name)
        if box is None:
            raise AssertionError(f"mount-created box {name} could not be reattached")
        yield box
    finally:
        await _remove_box_by_name(name)


async def _expect_mount_create_failure(mounts: list[dict], *, expected_code: str):
    """Require HTTP 400 and the specific mount failure diagnostic."""
    name = e2e_box_name()
    body = with_bounded_lifetime(
        {
            "image": DEFAULT_IMAGE,
            "name": name,
            "mounts": mounts,
        }
    )
    try:
        status, response = await asyncio.to_thread(
            request_json,
            "POST",
            auth_context().v1("boxes"),
            body,
            timeout=60,
        )
        assert status == 400, f"expected HTTP 400, got {status}: {response}"
        detail = json.dumps(response, sort_keys=True)
        assert expected_code in detail, (
            f"failure did not contain {expected_code}: {detail}"
        )
    finally:
        await _remove_box_by_name(name)


async def _expect_box_create_rejection(body: dict):
    """Assert a synchronous 400 and clean up if an implementation accepts it."""
    name = e2e_box_name()
    body = with_bounded_lifetime({**body, "name": name})
    try:
        status, response = await asyncio.to_thread(
            request_json,
            "POST",
            auth_context().v1("boxes"),
            body,
            timeout=30,
        )
        assert status == 400, f"expected 400, got {status}: {response}"
    finally:
        await _remove_box_by_name(name)


async def _seed_mount(
    rt, *, volume_id: str, commands: list[str], read_only: bool = False
):
    """Mount the volume root, run seed commands, and always delete the seeder."""
    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                volume_id,
                read_only=read_only,
            )
        ],
    ) as box:
        rc, _out, err = await _exec_failed(box, " && ".join(commands))
        if rc != 0:
            raise AssertionError(f"failed to seed volume ({rc}): {err}")


def _volume_mount(
    volume_id: str, *, read_only=False, sub_path: str | None = None, target=GUEST_PATH
):
    mount = {
        "type": "volume",
        "source": volume_id,
        "target": target,
        "read_only": read_only,
    }
    if sub_path is not None:
        mount["sub_path"] = sub_path
    return mount


def _volume_request(volume_id: str, *, read_only: bool):
    return [
        {
            "managed_volume": volume_id,
            "guest_path": GUEST_PATH,
            "read_only": read_only,
        }
    ]


@asynccontextmanager
async def _sdk_mount(rt, image, volume_id, *, read_only):
    name = e2e_box_name()
    options = boxlite.BoxOptions(
        image=image, volumes=_volume_request(volume_id, read_only=read_only)
    )
    try:
        box = await rt.create(options, name=name)
    except Exception:
        await _remove_box_by_name(name)
        raise
    try:
        yield box
    finally:
        await rt.remove(box.id, force=True)


async def _assert_read_only(box, path=GUEST_PATH):
    # A failed write alone could be a broken backend or an unmapped UID.
    await _exec_ok(
        box,
        f'awk \'$5 == "{path}" && $6 ~ /(^|,)ro(,|$)/ {{found=1}} '
        "END {exit !found}' /proc/self/mountinfo",
    )


@pytest.mark.asyncio
@mount_backends
async def test_read_only_mount_is_accepted_and_enforced(rt, image, managed_volume):
    """A RO request starts, reads seeded data, and cannot mutate the volume."""
    seed = f"whole-volume-{uuid.uuid4().hex}"
    async with _sdk_mount(rt, image, managed_volume["id"], read_only=False) as writer:
        rc, _out, err = await _exec_failed(
            writer, f"printf %s {seed} > {GUEST_PATH}/probe.txt"
        )
        assert rc == 0, f"seeding the volume failed ({rc}): {err}"

    async with _sdk_mount(rt, image, managed_volume["id"], read_only=True) as reader:
        await _assert_read_only(reader)
        out = await _exec_ok(reader, f"cat {GUEST_PATH}/probe.txt")
        assert out.strip() == seed

        # Exercise all destructive classes. If any command unexpectedly wins,
        # fail immediately rather than letting a later command hide the change.
        for label, script in {
            "create": f"echo {uuid.uuid4().hex} > {GUEST_PATH}/must-not-exist",
            "append": f"echo {uuid.uuid4().hex} >> {GUEST_PATH}/probe.txt",
            "modify": f"printf corrupted > {GUEST_PATH}/probe.txt",
            "delete": f"rm -f {GUEST_PATH}/probe.txt",
            "rename": f"mv {GUEST_PATH}/probe.txt {GUEST_PATH}/renamed.txt",
        }.items():
            rc, out, err = await _exec_failed(reader, script)
            assert rc != 0, f"{label} succeeded on a read-only volume: {out!r} {err!r}"

        # A guest remount attempt must not turn the share writable. The mount
        # command itself may be denied by the container's capability set; either
        # way, a subsequent write must still fail.
        await _exec_failed(reader, f"mount -o remount,rw {GUEST_PATH}")
        rc, out, err = await _exec_failed(
            reader, f"echo after-remount > {GUEST_PATH}/after-remount"
        )
        assert rc != 0, f"write succeeded after remount attempt: {out!r} {err!r}"
        await _exec_ok(
            reader,
            f"cd {GUEST_PATH} && test ! -e must-not-exist && "
            "test ! -e renamed.txt && test ! -e after-remount",
        )

        out = await _exec_ok(reader, f"cat {GUEST_PATH}/probe.txt")
        assert out.strip() == seed, "a rejected write changed the read-only volume"


@pytest.mark.asyncio
@mount_backends
async def test_mount_request_rejects_invalid_contract(managed_volume):
    """Bad mounts are rejected synchronously, before runner dispatch."""
    volume_id = managed_volume["id"]
    valid = _volume_mount(volume_id)
    cases = [
        (
            "bind source",
            {"mounts": [{**valid, "type": "bind", "source": "/host/data"}]},
        ),
        ("empty sub_path", {"mounts": [{**valid, "sub_path": ""}]}),
        ("absolute sub_path", {"mounts": [{**valid, "sub_path": "/team/backend"}]}),
        ("traversal sub_path", {"mounts": [{**valid, "sub_path": "team/../backend"}]}),
        ("null sub_path", {"mounts": [{**valid, "sub_path": None}]}),
        ("null read_only", {"mounts": [{**valid, "read_only": None}]}),
        (
            "volumes and mounts together",
            {
                "volumes": _volume_request(volume_id, read_only=False),
                "mounts": [valid],
            },
        ),
    ]

    for label, extra in cases:
        await _expect_box_create_rejection({"image": DEFAULT_IMAGE, **extra})


@pytest.mark.asyncio
@mount_backends
async def test_rw_subpath_is_created_and_persistent(rt, managed_volume):
    """Cloud RW creates missing nested directories and their data survives."""
    token = uuid.uuid4().hex
    backend = f"e2e/{token}/backend"

    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                managed_volume["id"],
                sub_path=backend,
            )
        ],
    ) as writer:
        await _exec_ok(writer, f"printf created-{token} > {GUEST_PATH}/marker")
        out = await _exec_ok(writer, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"created-{token}"

    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                managed_volume["id"],
                sub_path=backend,
            )
        ],
    ) as reader:
        out = await _exec_ok(reader, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"created-{token}"

    if managed_volume["storage_backend"] == "performance":
        async with _mounted_box(
            rt, mounts=[_volume_mount(managed_volume["id"])]
        ) as root:
            out = await _exec_ok(
                root, f"cd {GUEST_PATH} && test ! -e marker && cat {backend}/marker"
            )
            assert out.strip() == f"created-{token}"


@pytest.mark.asyncio
@mount_backends
async def test_rw_existing_subpath_hides_its_sibling(rt, managed_volume):
    """Mounting one existing directory must not expose another directory."""
    token = uuid.uuid4().hex
    backend = f"e2e/{token}/backend"
    await _seed_mount(
        rt,
        volume_id=managed_volume["id"],
        commands=[
            f"mkdir -p {GUEST_PATH}/{backend}",
            f"printf backend-{token} > {GUEST_PATH}/{backend}/marker",
            f"mkdir -p {GUEST_PATH}/e2e/{token}/other",
            f"printf sibling-{token} > {GUEST_PATH}/e2e/{token}/other/sibling-marker",
        ],
    )

    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                managed_volume["id"],
                sub_path=backend,
            )
        ],
    ) as box:
        out = await _exec_ok(box, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"backend-{token}"
        await _exec_ok(
            box,
            f"test ! -e {GUEST_PATH}/sibling-marker && "
            f"test ! -e {GUEST_PATH}/other && test ! -e {GUEST_PATH}/e2e",
        )
        rc, _out, err = await _exec_failed(
            box, f"printf rw-{token} > {GUEST_PATH}/writable"
        )
        assert rc == 0, f"existing RW subpath could not write: {err!r}"


@pytest.mark.asyncio
@mount_backends
async def test_ro_existing_subpath_is_read_only(rt, managed_volume):
    """An existing RO subpath is visible; destructive operations fail unchanged."""
    token = uuid.uuid4().hex
    backend = f"e2e/{token}/backend"
    await _seed_mount(
        rt,
        volume_id=managed_volume["id"],
        commands=[
            f"mkdir -p {GUEST_PATH}/{backend}",
            f"printf ro-{token} > {GUEST_PATH}/{backend}/marker",
        ],
    )

    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                managed_volume["id"],
                read_only=True,
                sub_path=backend,
            )
        ],
    ) as box:
        await _assert_read_only(box)
        out = await _exec_ok(box, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"ro-{token}"

        for label, script in {
            "create": f"echo no > {GUEST_PATH}/new",
            "append": f"echo no >> {GUEST_PATH}/marker",
            "modify": f"printf no > {GUEST_PATH}/marker",
            "delete": f"rm -f {GUEST_PATH}/marker",
            "rename": f"mv {GUEST_PATH}/marker {GUEST_PATH}/moved",
        }.items():
            rc, out, err = await _exec_failed(box, script)
            assert rc != 0, f"{label} succeeded on an RO subpath: {out!r} {err!r}"

        out = await _exec_ok(
            box, f"cd {GUEST_PATH} && test ! -e new && test ! -e moved && cat marker"
        )
        assert out.strip() == f"ro-{token}"


@pytest.mark.asyncio
@filestore_only
async def test_first_ro_mount_refuses_uninitialized_volume(managed_volume):
    """A second RO attempt must still fail: the first must not create the root."""
    for _ in range(2):
        await _expect_mount_create_failure(
            [_volume_mount(managed_volume["id"], read_only=True)],
            expected_code="VOLUME_SUBPATH_NOT_FOUND",
        )


@pytest.mark.asyncio
@mount_backends
async def test_ro_missing_subpath_fails_without_creating_dirs(rt, managed_volume):
    """RO must fail closed and leave every missing directory uncreated."""
    token = uuid.uuid4().hex
    backend = f"e2e/{token}/backend"

    # Filestore provisions the volume root on its first RW mount. A missing
    # root has the same error code as a missing subpath.
    if managed_volume["storage_backend"] == "performance":
        await _seed_mount(
            rt, volume_id=managed_volume["id"], commands=[f"test -d {GUEST_PATH}"]
        )
    await _expect_mount_create_failure(
        [_volume_mount(managed_volume["id"], read_only=True, sub_path=backend)],
        expected_code="VOLUME_SUBPATH_NOT_FOUND",
    )

    async with _mounted_box(
        rt, mounts=[_volume_mount(managed_volume["id"])]
    ) as checker:
        await _exec_ok(
            checker,
            f"test ! -e {GUEST_PATH}/e2e/{token} && test ! -e {GUEST_PATH}/{backend}",
        )


@pytest.mark.asyncio
@mount_backends
async def test_subpath_pointing_at_a_file_fails(rt, managed_volume):
    """A file is not a mountable directory; Runner/guest must fail closed."""
    token = uuid.uuid4().hex
    file_path = f"e2e/{token}/file"
    await _seed_mount(
        rt,
        volume_id=managed_volume["id"],
        commands=[
            f"mkdir -p {GUEST_PATH}/e2e/{token}",
            f"printf data > {GUEST_PATH}/{file_path}",
        ],
    )

    await _expect_mount_create_failure(
        [_volume_mount(managed_volume["id"], sub_path=file_path)],
        expected_code="VOLUME_SUBPATH_INVALID",
    )

    async with _mounted_box(
        rt, mounts=[_volume_mount(managed_volume["id"])]
    ) as checker:
        out = await _exec_ok(checker, f"cat {GUEST_PATH}/{file_path}")
        assert out.strip() == "data"


@pytest.mark.asyncio
@mount_backends
async def test_ro_and_rw_boxes_on_one_volume_are_isolated(rt, image, managed_volume):
    """One RO mount must not turn the shared backend read-only for another Box."""
    token = uuid.uuid4().hex
    seed = f"shared-{token}"

    volume_id = managed_volume["id"]
    async with _sdk_mount(rt, image, volume_id, read_only=False) as writer_seed:
        await _exec_ok(writer_seed, f"printf {seed} > {GUEST_PATH}/probe.txt")

    async with (
        _sdk_mount(rt, image, volume_id, read_only=True) as reader,
        _sdk_mount(rt, image, volume_id, read_only=False) as writer,
    ):
        out = await _exec_ok(reader, f"cat {GUEST_PATH}/probe.txt")
        assert out.strip() == seed

        rc, out, err = await _exec_failed(
            reader, f"echo no > {GUEST_PATH}/reader-write"
        )
        assert rc != 0, f"RO Box wrote to the shared volume: {out!r} {err!r}"

        marker = f"writer-{token}"
        rc, _out, err = await _exec_failed(
            writer, f"printf {marker} > {GUEST_PATH}/writer-marker"
        )
        assert rc == 0, f"RW Box lost write access while an RO Box was mounted: {err!r}"
        if managed_volume["storage_backend"] == "performance":
            out = await _exec_ok(
                reader,
                f"cd {GUEST_PATH} && test ! -e reader-write && cat writer-marker",
            )
            assert out.strip() == marker


@pytest.mark.asyncio
@mount_backends
async def test_ro_subpath_survives_stop_start(rt, managed_volume):
    """Restart must restore both target and RO semantics from persisted config."""
    token = uuid.uuid4().hex
    backend = f"e2e/{token}/backend"
    await _seed_mount(
        rt,
        volume_id=managed_volume["id"],
        commands=[
            f"mkdir -p {GUEST_PATH}/{backend}",
            f"printf restart-{token} > {GUEST_PATH}/{backend}/marker",
        ],
    )

    async with _mounted_box(
        rt,
        mounts=[
            _volume_mount(
                managed_volume["id"],
                read_only=True,
                sub_path=backend,
            )
        ],
    ) as box:
        out = await _exec_ok(box, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"restart-{token}"

        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        await box.start()
        await wait_for_box_state(rt, box.id, "running")

        await _assert_read_only(box)
        out = await _exec_ok(box, f"cat {GUEST_PATH}/marker")
        assert out.strip() == f"restart-{token}"
        rc, out, err = await _exec_failed(box, f"echo after-restart > {GUEST_PATH}/new")
        assert rc != 0, f"restart downgraded RO to RW: {out!r} {err!r}"


@pytest.mark.asyncio
@mount_backends
async def test_volume_contents_outlive_the_box_that_wrote_them(
    rt, image, managed_volume
):
    """The point of a managed volume: the bytes survive the box."""
    payload = f"written-by-{uuid.uuid4().hex[:8]}"

    async with _sdk_mount(rt, image, managed_volume["id"], read_only=False) as writer:
        await _exec_ok(writer, f"printf %s {payload} > {GUEST_PATH}/probe.txt")

    async with _sdk_mount(rt, image, managed_volume["id"], read_only=False) as reader:
        out = await _exec_ok(reader, f"cat {GUEST_PATH}/probe.txt")
        assert out.strip() == payload, (
            f"volume content did not survive the writing box: {out!r}"
        )


@pytest.mark.asyncio
@filestore_only
async def test_binary_io_and_metadata_across_boxes(rt, managed_volume):
    mounts = [_volume_mount(managed_volume["id"])]
    async with _mounted_box(rt, mounts=mounts) as writer:
        identity = await _exec_ok(
            writer,
            f"cd {GUEST_PATH} && python3 - <<'PY'\n"
            """import os
from pathlib import Path
p = Path('payload')
p.write_bytes(bytes(range(256)) * 1024)
with p.open('r+b') as f:
    f.seek(4095)
    f.write(b'box')
    f.truncate(131071)
with p.open('ab') as f:
    f.write(b'\\x00end')
    f.flush()
    os.fsync(f.fileno())
p.chmod(0o640)
Path('data').mkdir()
p.rename('data/saved')
Path('junk').touch()
Path('junk').unlink()
print(os.getuid(), os.getgid())
PY""",
        )
    expected = bytearray(bytes(range(256)) * 512)
    expected[4095:4098] = b"box"
    expected[-1:] = b"\x00end"
    async with _mounted_box(rt, mounts=mounts) as reader:
        out = await _exec_ok(
            reader,
            f"cd {GUEST_PATH} && test ! -e payload && test ! -e junk && "
            "stat -c '%u %g %a' data/saved && sha256sum data/saved && "
            "rm data/saved && rmdir data",
        )
        assert out.splitlines() == [
            f"{identity.strip()} 640",
            f"{hashlib.sha256(expected).hexdigest()}  data/saved",
        ]


@pytest.mark.asyncio
@filestore_only
@pytest.mark.parametrize("second", ["nfs", "object_storage"])
async def test_independent_volume_roots(rt, managed_volume, second):
    with _new_volume(
        filestore=second == "nfs", instance=managed_volume["instance"]
    ) as other:
        assert other["id"] != managed_volume["id"]
        if second == "nfs":
            assert other["instance"] == managed_volume["instance"]
        else:
            assert other["storage_backend"] != "performance"
        mounts = [
            _volume_mount(managed_volume["id"], target="/mnt/one"),
            _volume_mount(other["id"], target="/mnt/two"),
        ]
        async with _mounted_box(rt, mounts=mounts) as box:
            out = await _exec_ok(
                box,
                "echo a > /mnt/one/data && echo b > /mnt/two/data && "
                "cat /mnt/one/data /mnt/two/data",
            )
            assert out.splitlines() == ["a", "b"]


@pytest.mark.asyncio
@filestore_only
async def test_one_box_two_mount_permissions(rt, managed_volume):
    volume_id = managed_volume["id"]
    await _seed_mount(rt, volume_id=volume_id, commands=[f"mkdir {GUEST_PATH}/shared"])
    mounts = [
        _volume_mount(volume_id, target="/mnt/rw", sub_path="shared"),
        _volume_mount(volume_id, target="/mnt/ro", read_only=True, sub_path="shared"),
    ]
    async with _mounted_box(rt, mounts=mounts) as box:
        await _assert_read_only(box, "/mnt/ro")
        out = await _exec_ok(box, "echo original > /mnt/rw/file && cat /mnt/ro/file")
        assert out.strip() == "original"
        rc, _, err = await _exec_failed(box, "echo corrupt > /mnt/ro/file")
        assert rc != 0 and "read-only file system" in err.lower(), err
        assert (await _exec_ok(box, "cat /mnt/rw/file")).strip() == "original"


@pytest.mark.asyncio
@filestore_only
async def test_parallel_subpaths_are_independent(rt, managed_volume):
    volume_id = managed_volume["id"]
    mounts = [
        _volume_mount(volume_id, sub_path=f"team/{name}", target=f"/mnt/{name}")
        for name in ("first", "second")
    ]
    async with _mounted_box(rt, mounts=mounts) as box:
        await _exec_ok(box, "echo one > /mnt/first/file && echo two > /mnt/second/file")
    async with _mounted_box(rt, mounts=[_volume_mount(volume_id)]) as root:
        out = await _exec_ok(
            root,
            f"cd {GUEST_PATH} && test ! -e file && cat team/first/file team/second/file",
        )
        assert out.splitlines() == ["one", "two"]


@pytest.mark.asyncio
@filestore_only
async def test_subpath_never_follows_symlinks(rt, managed_volume):
    volume_id = managed_volume["id"]
    await _seed_mount(
        rt,
        volume_id=volume_id,
        commands=[f"cd {GUEST_PATH}", "mkdir real", "ln -s real alias"],
    )
    for path in ("alias", "alias/new"):
        await _expect_mount_create_failure(
            [_volume_mount(volume_id, sub_path=path)],
            expected_code="VOLUME_SUBPATH_INVALID",
        )
    async with _mounted_box(rt, mounts=[_volume_mount(volume_id)]) as root:
        await _exec_ok(root, f"cd {GUEST_PATH} && test -L alias && test ! -e real/new")


@pytest.mark.asyncio
@filestore_only
async def test_second_mount_failure_allows_retry(rt, managed_volume):
    volume_id = managed_volume["id"]
    await _seed_mount(
        rt, volume_id=volume_id, commands=[f"echo keep > {GUEST_PATH}/file"]
    )
    with _new_volume(filestore=True, instance=managed_volume["instance"]) as other:
        first = _volume_mount(volume_id)
        second = _volume_mount(other["id"], target="/mnt/other")
        await _expect_mount_create_failure(
            [first, {**second, "read_only": True}],
            expected_code="VOLUME_SUBPATH_NOT_FOUND",
        )
        async with _mounted_box(rt, mounts=[first, second]) as box:
            out = await _exec_ok(
                box,
                f"echo retry > /mnt/other/file && cat {GUEST_PATH}/file /mnt/other/file",
            )
            assert out.splitlines() == ["keep", "retry"]


@pytest.mark.asyncio
@filestore_only
async def test_stopped_box_keeps_volume_reference(rt, managed_volume):
    volume_id = managed_volume["id"]
    async with _mounted_box(rt, mounts=[_volume_mount(volume_id)]) as box:
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        status, body = await asyncio.to_thread(
            request_json, "DELETE", _volume_path(f"/{volume_id}")
        )
        assert status == 409, body


@pytest.mark.asyncio
@mount_backends
async def test_runtime_mount_and_unmount_managed_volume(rt, managed_volume):
    volume_id = managed_volume["id"]
    target = "/mnt/runtime-dynamic"
    async with _mounted_box(rt, mounts=[]) as box:
        with skip_unless_native_vmm(remote=STAGE_IS_REMOTE):
            added = await box.mount.add(
                boxlite.MountOptions(
                    managed_volume=volume_id,
                    target=target,
                    sub_path="dynamic/app",
                    read_only=False,
                )
            )
        assert added.managed_volume == volume_id
        assert added.target == target

        await _exec_ok(box, f"echo hot-mounted > {target}/probe.txt")
        listed = await box.mount.list()
        assert any(m.target == target and m.managed_volume == volume_id for m in listed)

        await box.mount.remove(target)
        listed_after = await box.mount.list()
        assert all(m.target != target for m in listed_after)
