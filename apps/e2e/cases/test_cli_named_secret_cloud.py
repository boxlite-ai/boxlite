"""Cloud identity lane: exercise the installed CLI against real Boxes and HTTPS."""

import asyncio
import os
import secrets
from contextlib import AsyncExitStack
from functools import partial
from urllib.parse import urlsplit
from uuid import UUID

import pytest
from conftest import E2E_AUTO_STOP_SECONDS, wait_for_box_state
from preview import require
from test_cli_entry import BOXLITE_BIN
from test_named_secret_lifecycle import (
    PREVIEW_HEADER,
    cleanup_cloud_secret,
    cloud_foreign_identity,
    cloud_request,
    destroy_cloud_box,
    guest_request,
    reserve_cloud_box,
    verdict_upstream,
    verify,
)


@pytest.fixture(scope="module")
def cli():
    if not BOXLITE_BIN:
        if os.getenv("BOXLITE_E2E_REQUIRE_IDENTITIES") == "1":
            pytest.fail("Cloud identity tests require the boxlite CLI")
        pytest.skip("boxlite CLI unavailable")
    return BOXLITE_BIN


async def invoke(
    binary, originals, identity, *args, pipe=None, env=None, warning=False, error=None
):
    # Never include argv, captured output or the environment in failure messages.
    process = await asyncio.create_subprocess_exec(
        binary,
        "--url",
        identity.url,
        "--path-prefix",
        identity.path_prefix,
        *args,
        env={**os.environ, "BOXLITE_API_KEY": identity.token, **(env or {})},
        stdin=asyncio.subprocess.PIPE if pipe else asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        out, err = await asyncio.wait_for(
            process.communicate(pipe.encode() if pipe else None), 75
        )
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    require(
        all(s.encode() not in out + err for s in (*originals, identity.token)),
        "CLI disclosed a credential",
    )
    require(
        err.count(b"WARNING: Passing secrets") == int(warning),
        "wrong plaintext warning count",
    )
    if error:
        require(
            process.returncode != 0
            and not out
            and error.lower().encode() in err.lower(),
            f"{args[0]} did not reject the request as expected",
        )
    else:
        require(process.returncode == 0, f"secret E2E command failed: {args[0]}")
    return out.decode().strip()


@pytest.mark.e2e
@pytest.mark.timeout(360)
async def test_cli_named_secret_cloud(cli, rt, image, e2e_auth):
    foreign = await asyncio.to_thread(cloud_foreign_identity, e2e_auth)
    owner_request = partial(cloud_request, e2e_auth)
    foreign_request = partial(cloud_request, foreign)
    boxes = e2e_auth.v1("boxes")
    suffix = secrets.token_hex(8)
    shared, private = f"e2e_org_{suffix}", f"e2e_inline_{suffix}"
    originals = (secrets.token_hex(32), secrets.token_hex(32))
    call = partial(invoke, cli, originals)
    owner = partial(call, e2e_auth)
    async with AsyncExitStack() as cleanup:
        _, uri = await cleanup.enter_async_context(
            verdict_upstream(rt, image, originals[1], shared=originals[0])
        )
        host = urlsplit(uri).hostname
        cleanup.push_async_callback(cleanup_cloud_secret, owner_request, shared)
        create = (
            "secret",
            "create",
            shared,
            "--host",
            host,
            "--header",
            "X-Test-Shared={value}",
        )
        sid = await owner(*create, "--value", originals[0], warning=True)
        require(len(sid) == 36 and str(UUID(sid)) == sid, "expected a single UUID")
        await owner(*create, pipe=originals[0], error="409")
        require(
            f"{sid}\t{shared}" in (await owner("secret", "ls")).splitlines(),
            "missing owner row",
        )
        other = await call(foreign, "secret", "ls")
        require(
            shared not in other and sid not in other, "foreign listing exposed metadata"
        )
        foreign_path = foreign.v1("boxes")
        denied = reserve_cloud_box(cleanup, foreign_request, foreign_path)
        await call(
            foreign,
            "create",
            "--name",
            denied,
            "--secret",
            shared,
            image,
            error="secret not found",
        )
        require(
            foreign_request("GET", f"{foreign_path}/{denied}")[0] == 404,
            "foreign Box created",
        )

        policy = f"name={private},host={host},header=X-Test-Private={{value}}"
        lifetime = ("--auto-stop", str(E2E_AUTO_STOP_SECONDS), "--no-auto-resume")
        name = reserve_cloud_box(cleanup, owner_request, boxes)
        box_id = await owner(
            "run",
            "-d",
            "--name",
            name,
            *lifetime,
            "--secret",
            shared,
            "--secret",
            f"{policy},value={originals[1]}",
            "--entrypoint",
            "sleep",
            image,
            "600",
            warning=True,
        )
        box = await rt.get(box_id)
        require(
            private not in await owner("secret", "list"),
            "inline secret became organization-owned",
        )
        policies = [("shared", shared), ("private", private)]
        await verify(box, uri, policies, originals)
        await guest_request(
            box, uri + "/private", 403, "missing header", headers=(PREVIEW_HEADER,)
        )
        await owner("secret", "rm", sid, error="409")
        await owner("stop", box_id)
        await wait_for_box_state(rt, box_id, "stopped")
        await owner("secret", "rm", sid, error="409")
        await owner("start", box_id)
        await verify(await rt.get(box_id), uri, policies, originals)
        await destroy_cloud_box(owner_request, boxes, box_id)
        require(
            await owner("secret", "rm", sid) == sid, "delete did not return the UUID"
        )
        require(
            await owner("secret", "delete", sid) == sid,
            "delete retry was not idempotent",
        )
        require(
            shared not in await owner("secret", "ls"), "deleted secret still listed"
        )

        # No organization secret remains. A new Box can use only its own bindings.
        name = reserve_cloud_box(cleanup, owner_request, boxes)
        box_id = await owner(
            "create",
            "--name",
            name,
            *lifetime,
            "--auto-delete",
            "0",  # create is detached. The exit stack owns deletion.
            "--secret",
            f"{policy},stdin",
            "--secret",
            f"name={shared},env=E2E_KEY,host={host},header=X-Test-Shared={{value}}",
            "--entrypoint",
            "sleep",
            image,
            "600",
            pipe=originals[1],
            env={"E2E_KEY": originals[0]},
        )
        await owner("start", box_id)
        await verify(await rt.get(box_id), uri, policies, originals)
        rows = await owner("secret", "ls")
        require(
            private not in rows and shared not in rows,
            "temporary bindings appeared in the store",
        )
        await destroy_cloud_box(owner_request, boxes, box_id)


@pytest.mark.e2e
@pytest.mark.parametrize("source", ["stdin", "env"])
async def test_cli_named_secret_cloud_private_inputs(cli, e2e_auth, source):
    await asyncio.to_thread(cloud_foreign_identity, e2e_auth)
    name = f"e2e_cli_{secrets.token_hex(8)}"
    value = secrets.token_hex(32)
    owner = partial(invoke, cli, (value,), e2e_auth)
    async with AsyncExitStack() as cleanup:
        cleanup.push_async_callback(
            cleanup_cloud_secret, partial(cloud_request, e2e_auth), name
        )
        args = (
            "secret",
            "create",
            name,
            "--host",
            "api.example.org",
            "--header",
            "X-Test={value}",
        )
        if source == "stdin":
            sid = await owner(*args, pipe=value + "\n")
        else:
            sid = await owner(*args, "--from-env", "E2E_KEY", env={"E2E_KEY": value})
        require(
            f"{sid}\t{name}" in (await owner("secret", "list")).splitlines(),
            "secret missing",
        )
        require(await owner("secret", "rm", sid) == sid, "unexpected delete output")
        require(name not in await owner("secret", "ls"), "secret still listed")
