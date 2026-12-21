"""REST E2E coverage for guest SSH through the hosted API and runner.

The Python SDK configures SSH (`POST /v1/{prefix}/boxes/{id}/ssh`), the CLI's
`boxlite ssh --tunnel` opens the box's public tunnel to the guest listener, and
the OpenSSH client logs in through the CLI's local port.
"""

from __future__ import annotations

import asyncio
import json
import os
import pwd
import shlex
import shutil
import subprocess
import tempfile
from pathlib import Path

import pytest
from box_cleanup import remove_box
from boxlite.errors import InvalidStateError

import boxlite

STEP_TIMEOUT = 60


@pytest.fixture
def keys():
    """Disposable keys: `host` for the guest, `alice` listed, `mallory` not."""
    for tool in ("ssh", "ssh-keygen"):
        if not shutil.which(tool):
            pytest.skip(f"{tool} not found")
    with tempfile.TemporaryDirectory() as directory:
        home = Path(directory).resolve()
        for name in ("host", "alice", "mallory"):
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "", "-f", str(home / name)],
                check=True,
                timeout=STEP_TIMEOUT,
            )
        yield home


@pytest.fixture
async def processes():
    """Starts subprocesses and kills and reaps every one at teardown."""
    started: list[asyncio.subprocess.Process] = []

    async def spawn(*args: str, **kwargs) -> asyncio.subprocess.Process:
        process = await asyncio.create_subprocess_exec(
            *args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs
        )
        started.append(process)
        return process

    yield spawn
    for process in started:
        if process.returncode is None:
            process.kill()
        await asyncio.wait_for(process.communicate(), STEP_TIMEOUT)


def _config(keys: Path) -> boxlite.SshConfig:
    return boxlite.SshConfig(
        listen_address="0.0.0.0:2222",
        host_private_key=(keys / "host").read_text(),
        accounts=[boxlite.SshAccount(login="alice", authorized_keys=[(keys / "alice.pub").read_text()])],
    )


def _ssh_args(keys: Path, port: int, identity: str, command: str) -> list[str]:
    return [
        "ssh", "-F", "none", "-p", str(port), "-i", str(keys / identity),
        "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20",
        "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={keys / 'known_hosts'}",
        "-l", "alice", "127.0.0.1", command,
    ]


async def _run_ssh(spawn, keys: Path, port: int, identity: str, command: str) -> tuple[int, str]:
    process = await spawn(*_ssh_args(keys, port, identity, command))
    out, _ = await asyncio.wait_for(process.communicate(), STEP_TIMEOUT)
    return process.returncode, out.decode()


async def _open_session(spawn, keys: Path, port: int) -> asyncio.subprocess.Process:
    session = await spawn(*_ssh_args(keys, port, "alice", "echo ready; sleep 300"))
    assert await asyncio.wait_for(session.stdout.readline(), STEP_TIMEOUT) == b"ready\n"
    return session


async def test_ssh_through_cli_forwarding(rt, image, cli, keys, processes, ssh_env):
    box = await rt.create(
        boxlite.BoxOptions(
            image=image,
            network=boxlite.NetworkSpec(inbound=boxlite.InboundNetworkSpec(mode="enabled")),
        )
    )
    try:
        await box.start()
        status = await box.ssh.configure(_config(keys))
        assert status.enabled and status.generation == 1
        assert status.host_key_fingerprint.startswith("SHA256:")

        forward = await processes(cli, "ssh", "--tunnel", box.id, env=ssh_env)
        bound = (await asyncio.wait_for(forward.stdout.readline(), STEP_TIMEOUT)).decode().strip()
        assert bound.startswith("tcp://127.0.0.1:"), bound
        port = int(bound.rsplit(":", 1)[1])
        (keys / "known_hosts").write_text(f"[127.0.0.1]:{port} {status.host_public_key}\n")

        code, out = await _run_ssh(processes, keys, port, "alice", "echo ssh-over-cloud")
        assert (code, out.strip()) == (0, "ssh-over-cloud")
        code, _ = await _run_ssh(processes, keys, port, "mallory", "true")
        assert code != 0

        session = await _open_session(processes, keys, port)
        status = await box.ssh.configure(_config(keys))
        assert status.generation == 2
        await asyncio.wait_for(session.wait(), 30)

        session = await _open_session(processes, keys, port)
        status = await box.ssh.disable()
        assert not status.enabled and status.generation == 2
        await asyncio.wait_for(session.wait(), 30)
    finally:
        await remove_box(rt, box.id)


async def test_saved_ssh_listener_can_be_reenabled(rt, image, keys, processes):
    network = boxlite.NetworkSpec(inbound=boxlite.InboundNetworkSpec(mode="enabled"))
    box = await rt.create(boxlite.BoxOptions(image=image, network=network))
    try:
        await box.start()
        configured = await box.ssh.configure(_config(keys))
        tunnel = await box.network.tunnel(("127.0.0.1", 2222))
        forwarder = await tunnel.forward(boxlite.SocketAddress.tcp())
        try:
            port = forwarder.local_addr().port
            (keys / "known_hosts").write_text(f"[127.0.0.1]:{port} {configured.host_public_key}\n")
            await _check_reenable(box, processes, keys, port, configured)
        finally:
            await forwarder.close()
    finally:
        await remove_box(rt, box.id)


async def _check_reenable(box, processes, keys, port, configured):
    await box.ssh.disable()
    assert not (await box.ssh.status()).enabled
    code, _ = await _run_ssh(processes, keys, port, "alice", "true")
    assert code != 0

    enabled = await box.ssh.enable()
    assert enabled.enabled
    assert enabled.host_key_fingerprint == configured.host_key_fingerprint
    assert enabled.listen_address == configured.listen_address
    assert (await box.ssh.status()).host_public_key == configured.host_public_key
    denied, _ = await _run_ssh(processes, keys, port, "mallory", "true")
    assert denied == 255
    session = await _open_session(processes, keys, port)
    repeated = await box.ssh.enable()
    assert repeated.generation == enabled.generation
    code, out = await _run_ssh(processes, keys, port, "alice", "echo resumed")
    assert (code, out.strip()) == (0, "resumed")
    assert session.returncode is None


async def test_ssh_status_reports_disabled_and_disable_rejects_stopped_box(rt, image):
    """Stopped SSH reports disabled; disable rejects without resuming the box."""
    box = await rt.create(boxlite.BoxOptions(image=image))
    try:
        await box.start()
        await box.stop()

        # Cloud stop acknowledges the request before the runner reports stopped.
        async def wait_until_stopped():
            while (await rt.get_info(box.id)).state.status != "stopped":
                await asyncio.sleep(0.1)

        await asyncio.wait_for(wait_until_stopped(), STEP_TIMEOUT)
        status = await box.ssh.status()
        assert (status.enabled, status.generation, status.listen_address) == (False, 0, "")
        assert (status.host_public_key, status.host_key_fingerprint) == ("", "")
        with pytest.raises(InvalidStateError):
            await box.ssh.disable()
        with pytest.raises(InvalidStateError):
            await box.ssh.enable()
        assert (await rt.get_info(box.id)).state.status == "stopped"
        status = await box.ssh.status()
        assert (status.enabled, status.generation, status.listen_address) == (False, 0, "")
        assert (status.host_public_key, status.host_key_fingerprint) == ("", "")
    finally:
        await remove_box(rt, box.id)


@pytest.fixture
def ssh_env(e2e_auth, keys):
    env = {k: v for k, v in os.environ.items() if not k.startswith("BOXLITE_")}
    return {
        **env,
        "HOME": str(keys),
        "BOXLITE_HOME": str(keys / "runtime"),
        "BOXLITE_API_KEY": e2e_auth.token,
        "BOXLITE_REST_URL": e2e_auth.url,
        "BOXLITE_REST_PATH_PREFIX": e2e_auth.path_prefix,
    }


@pytest.fixture
async def ssh_box(rt, image):
    network = boxlite.NetworkSpec(inbound=boxlite.InboundNetworkSpec(mode="enabled"))
    box = await rt.create(boxlite.BoxOptions(image=image, network=network))
    try:
        await box.start()
        yield box
    finally:
        await remove_box(rt, box.id)


async def test_cli_ssh_controls_and_proxy(ssh_box, cli, keys, ssh_env):
    async def control(*args):
        result = await asyncio.to_thread(
            subprocess.run,
            [cli, "ssh", ssh_box.id, *args], env=ssh_env, capture_output=True,
            check=True, timeout=STEP_TIMEOUT,
        )
        return json.loads(result.stdout)

    configured = await control(
        "--configure", "--login", "alice", "--host-key", str(keys / "host"),
        "--authorized-key", str(keys / "alice.pub"),
    )
    assert configured["enabled"] and configured["generation"] == 1
    assert configured["host_public_key"].split()[:2] == (keys / "host.pub").read_text().split()[:2]
    assert await control("--status") == configured
    assert not (await control("--disable"))["enabled"]
    assert not (await ssh_box.ssh.status()).enabled

    enabled = await control("--enable")
    assert enabled["enabled"] and enabled["host_public_key"] == configured["host_public_key"]
    assert await control("--status") == enabled
    assert (await ssh_box.ssh.status()).generation == enabled["generation"]

    # Invoke proxy mode explicitly, independently of the default SSH launcher.
    (keys / "known_hosts").write_text(f"guest {enabled['host_public_key']}\n")
    proxy = shlex.join([cli, "ssh", "--proxy", ssh_box.id]).replace("%", "%%")
    result = await asyncio.to_thread(
        subprocess.run,
        ["ssh", "-F", "none", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes",
         "-o", "StrictHostKeyChecking=yes", "-o", f"UserKnownHostsFile={keys / 'known_hosts'}",
         "-o", f"ProxyCommand={proxy}", "-i", str(keys / "alice"),
         "alice@guest", "echo via-proxy; exit 7"],
        env=ssh_env, capture_output=True, timeout=STEP_TIMEOUT, check=False,
    )
    assert result.returncode == 7 and result.stdout.strip() == b"via-proxy"
    assert await control("--status") == enabled


async def test_cli_ssh_launch(ssh_box, cli, ssh_env):
    result = await asyncio.to_thread(
        subprocess.run,
        [cli, "ssh", ssh_box.id], env=ssh_env,
        input=b"echo via-launch\nexit 7\n", capture_output=True,
        timeout=STEP_TIMEOUT, check=False,
    )
    assert result.returncode == 7 and b"via-launch" in result.stdout.splitlines()
    assert (await ssh_box.ssh.status()).enabled


def test_cli_ssh_install_rejects_unrelated_home(cli, keys, ssh_env):
    assert keys.resolve() != Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    result = subprocess.run(
        [cli, "ssh", "unconfigured", "--install-ssh-config"],
        env=ssh_env, capture_output=True, timeout=STEP_TIMEOUT, check=False,
    )
    assert result.returncode != 0 and b"HOME differs from the account home" in result.stderr
    assert not (keys / ".ssh").exists()


@pytest.mark.skipif(
    os.environ.get("BOXLITE_E2E_SSH_INSTALL") != "1",
    reason="Requires Ubuntu's libnss-wrapper for an isolated account home",
)
def test_cli_ssh_install_and_login(ssh_box, cli, keys, ssh_env):
    # OpenSSH resolves its home via getpwuid. Give both clients the same
    # temporary account directory without changing the runner's user database.
    uid, gid = os.getuid(), os.getgid()
    passwd = keys / "passwd"
    passwd.write_text(f"tester:x:{uid}:{gid}:tester:{keys}:/bin/sh\n")
    env = {
        **ssh_env,
        "LD_PRELOAD": "libnss_wrapper.so",
        "NSS_WRAPPER_PASSWD": str(passwd),
        "NSS_WRAPPER_GROUP": "/etc/group",
    }
    account = subprocess.run(
        ["getent", "passwd", str(uid)], env=env, capture_output=True,
        timeout=STEP_TIMEOUT, text=True, check=True,
    )
    assert account.stdout.split(":")[5] == str(keys)
    alias = "boxlite-e2e"
    config = keys / ".ssh/config"
    config.parent.mkdir(mode=0o700)
    original = "Host unrelated\n  HostName reserved.invalid\n"
    config.write_text(original)
    config.chmod(0o600)
    subprocess.run(
        [cli, "ssh", ssh_box.id, "--install-ssh-config", "--alias", alias],
        env=env, capture_output=True, check=True, timeout=STEP_TIMEOUT,
    )
    assert original in config.read_text()
    managed = keys / ".boxlite/ssh/config"
    assert f"Host {alias}\n" in managed.read_text()
    result = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", alias, "echo installed"],
        env=env, capture_output=True, check=True, timeout=STEP_TIMEOUT,
    )
    assert result.stdout.strip() == b"installed"
