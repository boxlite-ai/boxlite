"""Exercise Native VMM E2E gate without credentials or a running stack."""

from __future__ import annotations

from contextlib import asynccontextmanager
from types import SimpleNamespace
from unittest.mock import AsyncMock

import native_vmm
import pytest
import test_resize
import test_volumes
from boxlite.errors import InternalError, NotFoundError, UnsupportedError

import boxlite

NON_NATIVE_MESSAGES = [
    "CPU resize requires Native Linux x86_64",
    "CPU resize requires Native Linux x86_64 (code=13)",
    "resize requires the native Linux VMM",
    "online resize requires the native Linux VMM",
    "runtime directory mounts need the native VMM; box 01JQ1234 runs Libkrun (code=13)",
    "runtime directory mounts need the native VMM; box 01JQ1234 runs Firecracker",
]

UNRELATED_UNSUPPORTED_MESSAGES = [
    "server does not support box resize",
    "runtime directory mounts need a container without CAP_SYS_ADMIN; box 01JQ1234 keeps its configured capabilities",
    "runtime directory mounts need the native VMM; box 01JQ1234 runs Native",
    "fractional cpus requires the jailer",
    "CPU resize requires a workload without SYS_ADMIN",
    "shim has no disk control channel; restart with the current runtime",
    "offline disk grow requires the native VMM feature",
    "Filestore volumes are not supported in this deployment",
    "",
]


@pytest.fixture(autouse=True)
def verify_runner_saw_all_boxes(monkeypatch):
    # This module only simulates SDK errors, never a real Box.
    monkeypatch.delenv(native_vmm.REQUIRE_NATIVE_VMM_ENV, raising=False)
    yield


@pytest.mark.parametrize("message", NON_NATIVE_MESSAGES)
def test_remote_non_native_vmm_rejection_skips_by_default(message):
    with (
        pytest.raises(pytest.skip.Exception, match="requires Native VMM"),
        native_vmm.skip_unless_native_vmm(remote=True),
    ):
        raise UnsupportedError(message)


@pytest.mark.parametrize("env_value", ["", "0", "false", "true"])
def test_remote_non_one_require_env_still_skips(monkeypatch, env_value):
    monkeypatch.setenv(native_vmm.REQUIRE_NATIVE_VMM_ENV, env_value)
    with (
        pytest.raises(pytest.skip.Exception, match="requires Native VMM"),
        native_vmm.skip_unless_native_vmm(remote=True),
    ):
        raise UnsupportedError("CPU resize requires Native Linux x86_64 (code=13)")


@pytest.mark.parametrize("message", NON_NATIVE_MESSAGES)
def test_local_non_native_vmm_rejection_never_skips(message):
    with (
        pytest.raises(UnsupportedError, match="requires|need the native VMM"),
        native_vmm.skip_unless_native_vmm(remote=False),
    ):
        raise UnsupportedError(message)


@pytest.mark.parametrize("message", NON_NATIVE_MESSAGES)
def test_require_native_vmm_env_turns_remote_rejection_into_failure(monkeypatch, message):
    monkeypatch.setenv(native_vmm.REQUIRE_NATIVE_VMM_ENV, "1")
    with (
        pytest.raises(UnsupportedError),
        native_vmm.skip_unless_native_vmm(remote=True),
    ):
        raise UnsupportedError(message)


@pytest.mark.parametrize("message", UNRELATED_UNSUPPORTED_MESSAGES)
def test_unrelated_unsupported_error_never_skips_even_on_remote(message):
    with (
        pytest.raises(UnsupportedError),
        native_vmm.skip_unless_native_vmm(remote=True),
    ):
        raise UnsupportedError(message)


@pytest.mark.parametrize(
    "error",
    [
        NotFoundError("CPU resize requires Native Linux x86_64"),
        InternalError("runtime directory mounts need the native VMM; box 01JQ runs Libkrun"),
        RuntimeError("resize requires the native Linux VMM"),
    ],
)
def test_non_unsupported_exception_never_skips(error):
    with pytest.raises(type(error)), native_vmm.skip_unless_native_vmm(remote=True):
        raise error


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "remote,require_env,error,expect_skip",
    [
        (True, None, UnsupportedError("CPU resize requires Native Linux x86_64 (code=13)"), True),
        (True, "1", UnsupportedError("CPU resize requires Native Linux x86_64 (code=13)"), False),
        (False, None, UnsupportedError("CPU resize requires Native Linux x86_64 (code=13)"), False),
        (True, None, UnsupportedError("server does not support box resize"), False),
    ],
)
async def test_resize_case_gate_and_cleanup(
    monkeypatch, remote, require_env, error, expect_skip
):
    monkeypatch.setattr(test_resize, "STAGE_IS_REMOTE", remote)
    if require_env is not None:
        monkeypatch.setenv(native_vmm.REQUIRE_NATIVE_VMM_ENV, require_env)
    monkeypatch.setattr(boxlite, "BoxOptions", lambda **kwargs: SimpleNamespace(**kwargs), raising=False)

    async def fake_resize(**kwargs):
        if not kwargs:
            return SimpleNamespace(disk_size_gb=10)
        raise error

    box = SimpleNamespace(id="box-resize-1", resize=fake_resize)
    rt = SimpleNamespace(
        create=AsyncMock(return_value=box),
        remove=AsyncMock(),
    )

    if expect_skip:
        with pytest.raises(pytest.skip.Exception, match="requires Native VMM"):
            await test_resize.test_online_and_offline_box_resize(rt)
    else:
        with pytest.raises(UnsupportedError):
            await test_resize.test_online_and_offline_box_resize(rt)

    rt.remove.assert_awaited_once_with("box-resize-1", force=True)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "remote,require_env,error,expect_skip",
    [
        (
            True,
            None,
            UnsupportedError("runtime directory mounts need the native VMM; box 01JQ runs Libkrun (code=13)"),
            True,
        ),
        (
            True,
            "1",
            UnsupportedError("runtime directory mounts need the native VMM; box 01JQ runs Libkrun (code=13)"),
            False,
        ),
        (
            False,
            None,
            UnsupportedError("runtime directory mounts need the native VMM; box 01JQ runs Libkrun (code=13)"),
            False,
        ),
        (
            True,
            None,
            UnsupportedError(
                "runtime directory mounts need a container without CAP_SYS_ADMIN; box 01JQ keeps its configured capabilities"
            ),
            False,
        ),
    ],
)
async def test_runtime_mount_case_gate_and_cleanup(
    monkeypatch, remote, require_env, error, expect_skip
):
    monkeypatch.setattr(test_volumes, "STAGE_IS_REMOTE", remote)
    if require_env is not None:
        monkeypatch.setenv(native_vmm.REQUIRE_NATIVE_VMM_ENV, require_env)
    monkeypatch.setattr(boxlite, "MountOptions", lambda **kwargs: SimpleNamespace(**kwargs), raising=False)

    cleaned_up = False
    box = SimpleNamespace(
        id="box-mount-1",
        mount=SimpleNamespace(add=AsyncMock(side_effect=error)),
    )

    @asynccontextmanager
    async def fake_mounted_box(_rt, *, mounts):
        nonlocal cleaned_up
        assert mounts == []
        try:
            yield box
        finally:
            cleaned_up = True

    monkeypatch.setattr(test_volumes, "_mounted_box", fake_mounted_box)

    if expect_skip:
        with pytest.raises(pytest.skip.Exception, match="requires Native VMM"):
            await test_volumes.test_runtime_mount_and_unmount_managed_volume(
                None, {"id": "vol-1"}
            )
    else:
        with pytest.raises(UnsupportedError):
            await test_volumes.test_runtime_mount_and_unmount_managed_volume(
                None, {"id": "vol-1"}
            )

    assert cleaned_up
