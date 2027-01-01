"""End-to-end tests for BoxLite VM resource resize (CPU, memory, root disk).

Covers online resize on a running box, offline resize on a stopped box,
and idempotent resource query via empty resize().
"""

from __future__ import annotations

import asyncio

import pytest
from conftest import (
    DEFAULT_IMAGE,
    STAGE_IS_REMOTE,
    drain,
    e2e_box_name,
    wait_for_box_state,
)
from native_vmm import skip_unless_native_vmm

import boxlite


async def _exec_ok(box, script: str) -> str:
    ex = await box.exec("sh", ["-c", script], None)
    out, err = await drain(ex)
    rc = await asyncio.wait_for(ex.wait(), timeout=60)
    assert rc.exit_code == 0, f"{script!r} failed ({rc.exit_code}): {err!r}"
    return out.strip()


@pytest.mark.asyncio
async def test_online_and_offline_box_resize(rt):
    name = e2e_box_name()
    opts = boxlite.BoxOptions(
        image=DEFAULT_IMAGE,
        cpus=1,
        memory_mib=512,
        disk_size_gb=10,
    )
    box = await rt.create(opts, name=name)
    try:
        # Empty resize queries current allocation without mutating resources.
        current = await box.resize()
        assert current.disk_size_gb >= 10

        # Online multi-dimension resize while running.
        with skip_unless_native_vmm(remote=STAGE_IS_REMOTE):
            resized = await box.resize(cpus=2, memory_mib=1024, disk_size_gb=12)
        assert resized.cpus == pytest.approx(2.0)
        assert resized.memory_mib == 1024
        assert resized.disk_size_gb == 12

        info = await box.info()
        assert info.cpus == pytest.approx(2.0)
        assert info.memory_mib == 1024

        # Verify guest sees updated resources.
        nproc = int(await _exec_ok(box, "nproc"))
        assert nproc >= 2

        # Offline resize while stopped, then start and verify persistence.
        await box.stop()
        await wait_for_box_state(rt, box.id, "stopped")
        offline = await box.resize(cpus=2, memory_mib=1536, disk_size_gb=14)
        assert offline.memory_mib == 1536
        assert offline.disk_size_gb == 14

        await box.start()
        refreshed = await wait_for_box_state(rt, box.id, "running")
        assert refreshed.memory_mib == 1536
        assert refreshed.disk_size_gb == 14
    finally:
        await rt.remove(box.id, force=True)
