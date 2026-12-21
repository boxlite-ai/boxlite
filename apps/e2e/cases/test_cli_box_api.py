"""Cross-check CLI actions against Boxes created by the REST fixture."""

import asyncio
import json
import os
import subprocess
import tempfile
import tomllib

import pytest
from cli_process import run
from conftest import e2e_box_name, wait_for_box_state
from preview import api
from test_checkpoints import ready_checkpoint


@pytest.fixture
def cloud_cli(cli, e2e_auth, monkeypatch):
    # A developer's ambient API key may belong to a different organization.
    monkeypatch.setenv("BOXLITE_API_KEY", e2e_auth.token)
    monkeypatch.setenv("BOXLITE_REST_URL", e2e_auth.url)
    monkeypatch.setenv("BOXLITE_REST_PATH_PREFIX", e2e_auth.path_prefix)
    return cli


async def test_cli_restart_persists_binary_and_stop(cloud_cli, box, rt, tmp_path):
    source = tmp_path / "payload.bin"
    source.write_bytes(bytes(range(256)) * 257)
    target = f"{box.id}:/workspace/payload.bin"
    run(cloud_cli, "cp", str(source), target)
    run(cloud_cli, "restart", box.id, timeout=120)
    await wait_for_box_state(rt, box.id, "running")
    restored = tmp_path / "restored.bin"
    run(cloud_cli, "cp", target, str(restored))
    assert restored.read_bytes() == source.read_bytes()
    run(cloud_cli, "stop", box.id)
    await wait_for_box_state(rt, box.id, "stopped")


async def test_cli_targets_individual_sessions(cloud_cli, box):
    first = await box.exec("sleep", ["90"])
    second = await box.exec("sleep", ["90"])

    def live_ids():
        rows = json.loads(run(cloud_cli, "top", box.id, "--format", "json").stdout)
        return {row["execution_id"] for row in rows}

    assert {first.id(), second.id()} <= live_ids()
    run(cloud_cli, "signal", box.id, first.id(), "15")
    assert (await asyncio.wait_for(first.wait(), 15)).exit_code != 0
    assert second.id() in live_ids()
    run(cloud_cli, "kill", box.id, second.id())
    assert (await asyncio.wait_for(second.wait(), 15)).exit_code != 0
    assert not {first.id(), second.id()} & live_ids()


async def test_cli_api_and_stats_match_box(cloud_cli, box):
    details = json.loads(run(cloud_cli, "api", "GET", f"/boxes/{box.id}").stdout)
    assert details["box_id"] == box.id
    run(cloud_cli, "exec", box.id, "--", "true")
    rows = json.loads(run(cloud_cli, "stats", box.id, "--format", "json").stdout)
    values = {row["Metric"]: row["Value"] for row in rows}
    assert int(values["Commands"]) >= 1
    assert int(values["Errors"]) == 0


async def test_cli_checkpoint_inventory(cloud_cli, box, rt):
    await box.stop()
    await wait_for_box_state(rt, box.id, "stopped")
    name = e2e_box_name()
    try:
        key = run(
            cloud_cli, "checkpoint", "create", box.id, "--name", name, "--kind", "disk"
        ).stdout.strip()
        archive = await ready_checkpoint(rt.checkpoints, key)
        assert archive.name == name
        assert (
            key in run(cloud_cli, "checkpoint", "list", "--quiet").stdout.splitlines()
        )
        info = json.loads(run(cloud_cli, "checkpoint", "get", key).stdout)
        assert info["source_box_id"] == box.id
        assert info["kind"] == "disk"
        assert info["state"] == "ready"
        run(cloud_cli, "checkpoint", "delete", key)
        assert (
            key
            not in run(cloud_cli, "checkpoint", "list", "--quiet").stdout.splitlines()
        )
    finally:
        await rt.checkpoints.remove(name, force=True)


async def test_cli_attach_reads_live_output(cloud_cli, box, e2e_auth):
    reply = await api(
        e2e_auth,
        "POST",
        f"boxes/{box.id}/exec",
        {
            "command": "sh",
            "args": [
                "-c",
                "while [ ! -f /tmp/release ]; do echo ready; sleep 0.2; done; echo done; exit 7",
            ],
        },
    )
    assert reply.status == 201
    key = json.loads(reply.body)["execution_id"]
    process = await asyncio.create_subprocess_exec(
        cloud_cli,
        "attach",
        box.id,
        key,
        "--no-stdin",
        stdout=asyncio.subprocess.PIPE,
        stdin=asyncio.subprocess.DEVNULL,
    )
    try:
        async with asyncio.timeout(30):
            await process.stdout.readuntil(b"ready\n")
            release = await box.exec("touch", ["/tmp/release"])
            assert (await release.wait()).exit_code == 0
            output, _ = await process.communicate()
            assert b"done" in output
            assert process.returncode == 7
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()


def test_cli_auth_context_isolation(cli, e2e_auth):
    if e2e_auth.auth != "api-key":
        pytest.skip("Static key login requires an API key")
    env = {k: v for k, v in os.environ.items() if not k.startswith("BOXLITE_")}
    with tempfile.TemporaryDirectory() as home:

        def invoke(*args, key=None):
            result = subprocess.run(
                [cli, "--home", home, *args],
                env=env,
                input=key,
                capture_output=True,
                text=True,
                timeout=30,
                check=True,
            )
            return result.stdout.strip()

        for context in ("first", "second"):
            invoke(
                "--context",
                context,
                "auth",
                "login",
                "--url",
                e2e_auth.url,
                "--api-key-stdin",
                key=e2e_auth.token + "\n",
            )
        listing = invoke("context", "ls")
        assert "first" in listing and "second" in listing
        for context in ("first", "second"):
            invoke("context", "use", context)
            assert invoke("context", "show") == context
            status = invoke("auth", "status")
            assert e2e_auth.url in status and f"[{context}]" in status
        invoke("auth", "logout", "--yes")
        assert "Not logged in" in invoke("--context", "second", "auth", "status")
        assert "[first]" in invoke("--context", "first", "auth", "status")


def test_cli_app_init_links_existing_app(cloud_cli, tmp_path):
    name = os.environ.get("BOXLITE_E2E_APP")
    if not name:
        pytest.skip("Set BOXLITE_E2E_APP to an existing test App on dev")
    subprocess.run(
        [cloud_cli, "app", "init", "--app", name, "--no-agents-md"],
        cwd=tmp_path,
        check=True,
        timeout=45,
        capture_output=True,
    )
    manifest = tomllib.loads((tmp_path / "boxlite.toml").read_text())
    link = json.loads((tmp_path / ".boxlite/link.json").read_text())
    assert link["app"] == manifest["app"]["name"] == name
    assert link["env"] == "main"
    assert ".boxlite/" in (tmp_path / ".gitignore").read_text().splitlines()
