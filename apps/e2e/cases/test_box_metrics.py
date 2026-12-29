"""Per-box REST metrics from host counters, the running guest and gvproxy."""

from __future__ import annotations

import asyncio

import pytest
from conftest import drain
from e2e_auth import auth_context, request_json
from test_network_egress import REACHABLE_URL, _reaches

EXEC_COUNT = 3
MIB = 1024 * 1024

# Keep the allocation and file alive until the client finishes sampling.
RESOURCE_LOAD = """
import hashlib
import os
import select
import sys
import tempfile

data = b"x" * (64 * 1024 * 1024)
with tempfile.TemporaryFile(dir=".") as disk:
    disk.write(memoryview(data)[:16 * 1024 * 1024])
    disk.flush()
    os.fsync(disk.fileno())
    print("R", flush=True)
    while not select.select([sys.stdin], [], [], 0)[0]:
        hashlib.sha256(data).digest()
    input()
"""


@pytest.mark.asyncio
@pytest.mark.smoke
async def test_box_metrics_count_the_execs_that_ran(box):
    for i in range(EXEC_COUNT):
        ex = await box.exec("sh", ["-c", f"echo metric-probe-{i}"], None)
        out, _ = await drain(ex)
        rc = await asyncio.wait_for(ex.wait(), timeout=30)
        assert rc.exit_code == 0, f"probe exec {i} failed: {rc.exit_code}"
        assert f"metric-probe-{i}" in out, f"probe exec {i} lost stdout: {out!r}"

    # The runner counts on its own clock, so give it a few samples' grace
    # rather than asserting on the first read.
    executed = -1
    for _ in range(20):
        metrics = await box.metrics()
        executed = metrics.commands_executed_total
        if executed >= EXEC_COUNT:
            break
        await asyncio.sleep(0.5)

    assert executed >= EXEC_COUNT, (
        f"box reported {executed} commands executed after {EXEC_COUNT} execs"
    )
    assert metrics.exec_errors_total == 0, (
        f"successful execs recorded as errors: {metrics.exec_errors_total}"
    )
    for name in ("memory_bytes", "cpu_percent"):
        value = getattr(metrics, name)
        assert value is None or value >= 0, f"{name} reported as {value!r}"


@pytest.mark.asyncio
async def test_box_metrics_track_host_cpu_and_guest_memory_and_disk(box):
    async with asyncio.timeout(30):
        before = await box.metrics()
        assert before.memory_bytes is not None and before.memory_total_bytes is not None
        assert (
            before.disk_used_bytes is not None and before.disk_total_bytes is not None
        )

        load = await box.exec(
            "python3",
            ["-c", RESOURCE_LOAD],
            cwd="/workspace",
            timeout_secs=30,
        )
        stdin = load.stdin()
        try:
            # A one-byte readiness marker survives WebSocket frame boundaries.
            assert (await anext(load.stdout(), "")).startswith("R"), (
                "load failed to start"
            )
            # Start the CPU window after allocation and fsync have finished.
            await box.metrics()
            for _ in range(4):
                await asyncio.sleep(0.25)
                sample = await box.metrics()
                if sample.cpu_percent is not None and sample.cpu_percent > 0:
                    break
        finally:
            await stdin.send_input(b"done\n")
        assert (await load.wait()).exit_code == 0

    assert sample.cpu_percent is not None and 0 < sample.cpu_percent <= 100
    assert sample.memory_total_bytes == before.memory_total_bytes
    assert sample.disk_total_bytes == before.disk_total_bytes
    assert sample.memory_bytes is not None and sample.disk_used_bytes is not None
    assert sample.memory_bytes <= sample.memory_total_bytes
    assert sample.disk_used_bytes <= sample.disk_total_bytes
    assert sample.memory_bytes - before.memory_bytes >= 32 * MIB
    assert sample.disk_used_bytes - before.disk_used_bytes >= 8 * MIB


@pytest.mark.asyncio
async def test_box_metrics_track_network_traffic(box):
    async with asyncio.timeout(60):
        before = await box.metrics()
        assert await _reaches(box, REACHABLE_URL), (
            "guest could not reach the egress probe"
        )
        after = await box.metrics()

    for field in ("network_bytes_sent", "network_bytes_received"):
        initial, final = getattr(before, field), getattr(after, field)
        assert initial is not None and final is not None, f"missing {field}"
        assert final > initial, f"{field} did not increase: {initial} -> {final}"


@pytest.mark.asyncio
async def test_metrics_for_unknown_box_is_not_found():
    # Same bogus id shape as test_error_code_mapping.py:134 — the lookup, not
    # the id syntax, is what must produce the 404.
    bogus_id = "00000000-0000-0000-0000-000000000000"
    status, body = request_json("GET", auth_context().v1(f"boxes/{bogus_id}/metrics"))
    assert status == 404, f"metrics on an unknown box returned {status}: {body}"
