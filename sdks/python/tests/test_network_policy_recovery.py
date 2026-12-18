"""Exercise interrupted ordinary replacements against a guest and its real proxy."""

from __future__ import annotations

import asyncio
import json
import re
import secrets
import sys
import tempfile
from pathlib import Path

import pytest

import boxlite

pytestmark = [pytest.mark.integration, pytest.mark.asyncio]
HOST = "192.168.127.254"


class Arrivals(asyncio.DatagramProtocol):
    def __init__(self):
        self.seen = set()

    def datagram_received(self, data, addr):
        self.seen.add(data)

    async def reply(self, reader, writer):
        try:
            line = await asyncio.wait_for(reader.readline(), 5)
            if not line:
                return
            token = line.split()[1].lstrip(b"/")
            self.seen.add(token)
            writer.write(b"HTTP/1.0 200 OK\r\nConnection: close\r\n\r\n" + token)
            await writer.drain()
        finally:
            writer.close()

    async def check(self, box, port, allowed):
        token = secrets.token_hex(8)
        url = f"http://{HOST}:{port}/{token}"
        tcp = await box.exec(
            "wget", ["-q", "-T", "5" if allowed else "2", "-O", "-", url]
        )
        response = "".join([part async for part in tcp.stdout()])
        status = (await tcp.wait()).exit_code
        assert status not in (126, 127)
        assert (status == 0) == allowed
        if allowed:
            assert response == token
        udp = await box.exec(
            "sh",
            [
                "-c",
                'printf %s "$1" | nc -u -w 1 "$2" "$3"',
                "probe",
                "u" + token,
                HOST,
                str(port),
            ],
        )
        assert (await udp.wait()).exit_code == 0
        await asyncio.sleep(0.15)
        assert (token.encode() in self.seen) == allowed
        assert (("u" + token).encode() in self.seen) == allowed


async def saved(db, box_id):
    # Keep Python's SQLite connection outside the Runtime's process-wide file locks.
    reader = await asyncio.create_subprocess_exec(
        sys.executable,
        "-c",
        "import sqlite3, sys\n"
        "db = sqlite3.connect('file:' + sys.argv[1] + '?mode=ro', uri=True)\n"
        "print(db.execute('SELECT json FROM box_state WHERE id=?', (sys.argv[2],)).fetchone()[0])",
        str(db),
        box_id,
        stdout=asyncio.subprocess.PIPE,
    )
    result, _ = await asyncio.wait_for(reader.communicate(), 8)
    assert reader.returncode == 0
    return json.loads(result)["outbound_policy"]


async def replace(box, mode):
    await box.network.update_outbound(
        boxlite.OutboundNetworkSpec(mode=mode, allow_net=[])
    )


async def contend(box, db):
    # A separate process owns the SQLite lock, independently of the SDK runtime.
    writer = await asyncio.create_subprocess_exec(
        sys.executable,
        "-c",
        "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1])\n"
        "c.execute('BEGIN IMMEDIATE')\nprint('locked', flush=True)\nsys.stdin.read()\nc.rollback()",
        str(db),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        assert await asyncio.wait_for(writer.stdout.readline(), 5) == b"locked\n"
        with pytest.raises(Exception, match="locked|busy"):
            await asyncio.wait_for(replace(box, "enabled"), 5)
    finally:
        writer.stdin.close()
        try:
            assert await asyncio.wait_for(writer.wait(), 5) == 0
        except asyncio.TimeoutError:
            writer.kill()
            await writer.wait()
            raise


async def interrupt(box, path, fault):
    original = path.with_name("real.sock")
    applied = asyncio.Event()
    release = asyncio.Event()
    finish = asyncio.Event()
    requests = []
    handlers = []

    async def relay(reader, writer):
        peer = None
        try:
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            method, route, _ = head.split(b"\r\n", 1)[0].split()
            length = re.search(rb"(?im)^content-length: (\d+)", head)
            body = await reader.readexactly(int(length[1])) if length else b""
            upstream, peer = await asyncio.open_unix_connection(str(original))
            peer.write(head[:-2] + b"Connection: close\r\n\r\n" + body)
            await peer.drain()
            reply = await asyncio.wait_for(upstream.read(), 5)
            if route == b"/network/outbound":
                requests.append(method)
                assert reply.split()[1] == b"200"
                if method == b"PUT":
                    applied.set()
                    await asyncio.wait_for(release.wait(), 5)
                    if fault != "cancel":
                        return
                elif fault == "timeout" and applied.is_set():
                    await asyncio.wait_for(finish.wait(), 16)
                    return
            writer.write(reply)
            await writer.drain()
        finally:
            if peer:
                peer.close()
            writer.close()

    def accept(reader, writer):
        handlers.append(asyncio.create_task(relay(reader, writer)))

    path.rename(original)
    try:
        async with await asyncio.start_unix_server(accept, path=str(path)):
            update = asyncio.create_task(replace(box, "enabled"))
            try:
                await asyncio.wait_for(applied.wait(), 6)
                assert not update.done()
                if fault == "cancel":
                    update.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await update
                release.set()
                if fault == "timeout":
                    started = asyncio.get_running_loop().time()
                    with pytest.raises(Exception, match="gvproxy"):
                        await asyncio.wait_for(update, 15)
                    assert asyncio.get_running_loop().time() - started >= 9
                elif fault == "lost":
                    await asyncio.wait_for(update, 12)
            finally:
                release.set()
                finish.set()
                if not update.done():
                    update.cancel()
                await asyncio.gather(update, return_exceptions=True)
                await asyncio.wait_for(asyncio.gather(*handlers), 6)
    finally:
        if path.is_socket():
            path.unlink()
        original.rename(path)
    expected = [b"GET", b"PUT"]
    if fault != "cancel":
        expected.append(b"GET")
    assert requests == expected


@pytest.mark.parametrize("fault", ["busy", "cancel", "lost", "timeout"])
async def test_network_policy_interrupted_update(test_registries, fault):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="bl01-") as directory:
        home = Path(directory)
        runtime = boxlite.Boxlite(
            boxlite.Options(home_dir=directory, image_registries=test_registries)
        )
        arrivals = Arrivals()
        async with await asyncio.start_server(arrivals.reply, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            udp, _ = await asyncio.get_running_loop().create_datagram_endpoint(
                lambda: arrivals, local_addr=("127.0.0.1", port)
            )
            try:
                await asyncio.wait_for(
                    exercise(runtime, home, arrivals, port, fault), 120
                )
            finally:
                udp.close()


async def exercise(runtime, home, arrivals, port, fault):
    box = await runtime.create(
        boxlite.BoxOptions(
            image="alpine:latest", cmd=["sleep", "300"], auto_remove=False
        )
    )
    box_id = box.id
    db = home / "db/boxlite.db"

    async def check(mode, live):
        assert await saved(db, box_id) == {"mode": mode, "allow_net": []}
        policy = (await box.info()).network.outbound
        assert policy.mode == mode and not policy.allow_net
        await asyncio.wait_for(arrivals.check(box, port, live), 12)

    try:
        await box.start()
        await arrivals.check(box, port, True)
        await replace(box, "disabled")
        await check("disabled", False)
        if fault == "busy":
            await contend(box, db)
            await check("disabled", False)
            await replace(box, "enabled")
        else:
            (path,) = home.glob("boxes/*/sockets/gvproxy-ctl.sock")
            await interrupt(box, path, fault)
            if fault == "timeout":
                await check("disabled", True)
                await replace(box, "enabled")
            if fault == "cancel":
                # The SDK waiter has gone away. Wait for the independent writer.
                for _ in range(100):
                    if (await saved(db, box_id))["mode"] == "enabled":
                        break
                    await asyncio.sleep(0.05)
        await check("enabled", True)
        await box.stop()
        box = await runtime.get(box_id)
        await box.start()
        await check("enabled", True)
    finally:
        await asyncio.wait_for(runtime.remove(box_id, force=True), 20)
