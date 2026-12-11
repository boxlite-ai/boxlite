"""Opt-in CPU acceptance against the managed local Cloud/Runner stack.

Run explicitly: make test:e2e E2E_ARGS=cases/fractional_cpus_acceptance.py.
Host cgroups are required, so this file is outside default remote-stage discovery.
"""
from __future__ import annotations

import asyncio
import json
import math
import os
import sqlite3
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import boxlite
import pytest

from conftest import drain
from network_fixtures import state


def runner_instance(box_id: str) -> tuple[int, str]:
    # This acceptance requires the managed local Runner's actual runtime home.
    # A missing home is a setup failure, never a skipped enforcement assertion.
    home = Path(os.environ["BOXLITE_HOME_DIR"])
    database = home / "db" / "boxlite.db"
    with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as db:
        row = db.execute(
            "SELECT s.pid, c.id FROM box_config c JOIN box_state s ON c.id=s.id WHERE c.name=?",
            (box_id,),
        ).fetchone()
    assert row and row[0], f"no running Runner VM for {box_id}"
    return row[0], row[1]


def assert_host_quota(box_id: str, cpus: float) -> None:
    pid, runtime_id = runner_instance(box_id)
    membership = Path(f"/proc/{pid}/cgroup").read_text()
    relative = next(line[3:] for line in membership.splitlines() if line.startswith("0::"))
    assert Path(relative).parts[-2:] == ("boxlite", runtime_id), relative
    quota = (Path("/sys/fs/cgroup") / relative.lstrip("/") / "cpu.max").read_text().strip()
    assert quota == f"{round(cpus * 100_000)} 100000", quota


@pytest.mark.asyncio
@pytest.mark.parametrize("cpus", [1, 2, 0.125, 0.5, 1.5])
async def test_cpu_quota_cloud_create_restart(rt, cpus):
    image = "alpine:3.21"
    box = await rt.create(boxlite.BoxOptions(image=image, cpus=cpus, memory_mib=1024))
    try:
        assert (await box.info()).cpus == cpus
        assert (await rt.get_info(box.id)).cpus == cpus
        assert next(info for info in await rt.list_info() if info.id == box.id).cpus == cpus
        execution = await box.exec("nproc", [])
        stdout, _ = await drain(execution)
        assert int(stdout.strip()) == math.ceil(cpus)
        assert_host_quota(box.id, cpus)
        await box.stop()
        await state(rt, box.id, "stopped")
        reopened = await rt.get(box.id)
        assert (await reopened.info()).cpus == cpus
        await reopened.start()
        await state(rt, box.id, "running")
        assert_host_quota(box.id, cpus)
    finally:
        await remove_settled(rt, box.id)


async def remove_settled(rt, box_id: str) -> None:
    deadline = asyncio.get_running_loop().time() + 60
    while True:
        try:
            await rt.remove(box_id, force=True)
            return
        except boxlite.InvalidArgumentError as error:
            if "state change in progress" not in str(error).lower():
                raise
            if asyncio.get_running_loop().time() >= deadline:
                raise
            await asyncio.sleep(0.2)


async def runner_post(path: str, body: dict) -> None:
    def send():
        request = Request(
            os.environ["DEFAULT_RUNNER_API_URL"] + path,
            data=json.dumps(body).encode(),
            headers={
                "Authorization": "Bearer " + os.environ["BOXLITE_RUNNER_TOKEN"],
                "Content-Type": "application/json",
            },
            method="POST",
        )
        with urlopen(request, timeout=120) as response:
            assert response.status in (200, 201, 204)
    await asyncio.to_thread(send)


@pytest.mark.asyncio
async def test_fractional_cpus_runner_v0_create_and_recover(rt):
    image = "alpine:3.21"
    # Keep a real Cloud row so Runner reconciliation recognizes this VM while
    # the legacy HTTP entry points recreate it with the same allocation.
    box = await rt.create(boxlite.BoxOptions(image=image, cpus=0.125, memory_mib=1024))
    body = {"id": box.id, "image": image, "osUser": "root", "cpuQuota": 0.125,
            "memoryQuota": 1, "storageQuota": 1, "outboundEnabled": True}
    try:
        await runner_post(f"/boxes/{box.id}/destroy", {})
        await runner_post("/boxes", body)
        assert_host_quota(box.id, 0.125)
        instance = runner_instance(box.id)
        for invalid in (0, 0.124, 0.1251):
            with pytest.raises(HTTPError) as error:
                await runner_post(f"/boxes/{box.id}/recover", {
                    **body, "cpuQuota": invalid, "errorReason": "acceptance",
                })
            assert error.value.code == 400
            assert runner_instance(box.id) == instance
            assert_host_quota(box.id, 0.125)
        await runner_post(f"/boxes/{box.id}/recover", {**body, "errorReason": "acceptance"})
        assert_host_quota(box.id, 0.125)
        assert (await rt.get_info(box.id)).cpus == 0.125
    finally:
        await remove_settled(rt, box.id)
