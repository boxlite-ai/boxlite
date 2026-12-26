"""Mixed Box secrets through a real Runner, with Cloud and database checks."""

import asyncio
import hashlib
import json
import os
import re
import secrets
import subprocess
from contextlib import AsyncExitStack, asynccontextmanager
from functools import partial
from pathlib import Path
from urllib.parse import urlencode, urlsplit
from uuid import UUID

import pytest
from conftest import drain, e2e_box_name, wait_for_box_state, with_bounded_lifetime
from e2e_auth import (
    E2EAuthContext,
    api_key_permissions,
    discover_path_prefix,
    load_profile,
    request_json,
)
from network_fixtures import prepare, service_box, state
from preview import access, require

import boxlite

PREVIEW_HEADER = "X-BoxLite-Skip-Preview-Warning: true"


async def verify_environment(box, placeholders, original_values):
    require(box is not None, "Box unavailable for the environment check")
    marker = "E2E_ENV_COMPLETE"
    execution = await box.exec("sh", ["-c", f"env && printf '\\n{marker}\\n'"], None)
    stdout, stderr = await drain(execution)
    require((await execution.wait()).exit_code == 0, "guest environment unavailable")
    require(stdout.endswith(f"\n{marker}\n"), "guest environment output was incomplete")
    require(
        all(value not in stdout + stderr for value in original_values),
        "guest environment contains an original value",
    )
    require(
        {line for line in stdout.splitlines() if line.startswith("BOXLITE_SECRET_")}
        == {
            f"BOXLITE_SECRET_{name.upper()}={value}"
            for name, value in placeholders.items()
        },
        "guest secret environment differs from the expected placeholders",
    )


async def verify(box, uri, policies, original_values):
    await verify_environment(
        box, {name: f"<BOXLITE_SECRET:{name}>" for _, name in policies}, original_values
    )
    for path, _ in policies:
        headers = (PREVIEW_HEADER, f"X-Test-{path}: dummy")
        await guest_request(
            box, f"{uri}/{path}", 204, f"{path} verdict", headers=headers
        )


def private_count(box_id, service):
    proc = subprocess.run(
        ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-v", f"box={box_id}"],
        input="SELECT count(*) FROM secret WHERE scope='box' AND box_id=:'box';",
        env={**os.environ, "PGSERVICE": service},
        check=False,
        capture_output=True,
        text=True,
        timeout=10,
    )
    require(proc.returncode == 0, "Secret Server database check failed")
    return int(proc.stdout.strip())


def listed_secret(secret_id=None, *, name=None, request=request_json):
    query = {"pageSize": 100}
    while True:
        status, page = request("GET", "/v1/secrets?" + urlencode(query))
        require(status == 200, "organization secret listing failed")
        for item in page["secrets"]:
            require(
                set(item) == {"id", "name", "hosts", "headers", "placeholder"},
                "unexpected organization secret list fields",
            )
            if item["id"] == secret_id or item["name"] == name:
                return item
        if "next_page_token" not in page:
            return None
        query["pageToken"] = page["next_page_token"]


async def delete_after_destruction(path, *, request=request_json, timeout=180):
    async with asyncio.timeout(timeout):
        while True:
            status, _ = await asyncio.to_thread(request, "DELETE", path)
            if status == 204:
                return
            require(status == 409, "organization secret deletion failed")
            await asyncio.sleep(1)


@asynccontextmanager
async def verdict_upstream(rt, image, private, *, shared=None, name=None):
    program = (Path(__file__).parents[1] / "fixtures/secret_verdict.py").read_text()
    shared_digest = hashlib.sha256(shared.encode()).hexdigest() if shared else "-"
    private_digest = hashlib.sha256(private.encode()).hexdigest()
    async with service_box(
        rt,
        image,
        name=name,
        entrypoint=["python3", "-u", "-c", program, shared_digest, private_digest],
    ) as (server, _):
        tunnel = await prepare(server)
        uri = tunnel.uri().rstrip("/")
        target = urlsplit(uri)
        require(
            target.scheme == "https" and target.hostname,
            "verdict upstream requires HTTPS",
        )
        async with asyncio.timeout(45):
            while True:
                control = await access(
                    uri + "/private", headers={"X-BoxLite-Skip-Preview-Warning": "true"}
                )
                if control.status not in (502, 503):
                    break
                await asyncio.sleep(0.2)
        require(
            control.status == 403 and not control.body,
            "verdict upstream must reject a request with no credential",
        )
        yield uri


@pytest.mark.e2e
async def test_named_secret_lifecycle(rt, image, e2e_auth):
    service = os.getenv("BOXLITE_E2E_SECRET_PGSERVICE")
    if not service:
        pytest.skip(
            "requires a libpq service for the disposable Secret Server database"
        )
    foreign = load_profile(os.environ["BOXLITE_E2E_FOREIGN_PROFILE"])
    require(
        foreign["url"].rstrip("/") == e2e_auth.url.rstrip("/"),
        "profiles must use the same API",
    )
    foreign_prefix = discover_path_prefix(e2e_auth.url, foreign["api_key"])
    require(
        foreign_prefix
        and e2e_auth.path_prefix
        and foreign_prefix != e2e_auth.path_prefix,
        "profiles must belong to different organizations",
    )
    shared_name = "shared_" + secrets.token_hex(6)
    shared, private = secrets.token_hex(32), secrets.token_hex(32)
    async with verdict_upstream(rt, image, private, shared=shared) as uri:
        host = urlsplit(uri).hostname
        status, identity = request_json(
            "POST",
            "/v1/secrets",
            {
                "name": shared_name,
                "value": shared,
                "hosts": [host],
                "headers": {"X-Test-Shared": "{value}"},
            },
        )
        require(
            status == 201
            and set(identity) == {"id", "name"}
            and identity["name"] == shared_name,
            "organization secret creation failed",
        )
        ref = {"secret": shared_name}
        inline = boxlite.Secret(
            "private", private, [host], headers={"X-Test-Private": "{value}"}
        )
        other = boxlite.Boxlite.rest(
            boxlite.BoxliteRestOptions(
                url=foreign["url"],
                credential=boxlite.ApiKeyCredential(foreign["api_key"]),
                path_prefix=foreign_prefix,
            )
        )
        path = "/v1/secrets/" + identity["id"]
        async with AsyncExitStack() as boxes:
            boxes.push_async_callback(delete_after_destruction, path)
            require(
                listed_secret(identity["id"])
                == {
                    **identity,
                    "hosts": [host],
                    "headers": {"X-Test-Shared": "{value}"},
                    "placeholder": f"<BOXLITE_SECRET:{shared_name}>",
                },
                "listed organization secret policy differs from the saved policy",
            )
            try:
                try:
                    unexpected = await other.create(
                        boxlite.BoxOptions(image=image, secrets=[ref])
                    )
                except boxlite.NotFoundError as err:
                    require(
                        "secret not found" in str(err).lower(),
                        "expected a missing organization secret",
                    )
                else:
                    await other.remove(unexpected.id, force=True)
                    pytest.fail("another organization resolved the private name")
            finally:
                other.close()
            a = await rt.create(
                boxlite.BoxOptions(
                    image=image, auto_remove=False, secrets=[inline, ref]
                )
            )
            async with AsyncExitStack() as owner:
                owner.push_async_callback(rt.remove, a.id, force=True)
                original_values = (shared, private)
                shared_policy = ("shared", shared_name)
                mixed = [("private", "private"), shared_policy]
                await verify(a, uri, mixed, original_values)
                assert private_count(a.id, service) == 1
                await a.stop()
                await state(rt, a.id, "stopped")
                assert private_count(a.id, service) == 1
                require(
                    request_json("DELETE", path)[0] == 409,
                    "stopped Box lost its reference",
                )
                b = await rt.create(boxlite.BoxOptions(image=image, secrets=[ref]))
                boxes.push_async_callback(rt.remove, b.id, force=True)
                await verify(b, uri, [shared_policy], original_values)
                await a.start()
                await state(rt, a.id, "running")
                await verify(a, uri, mixed, original_values)
            async with asyncio.timeout(180):
                while private_count(a.id, service):
                    await asyncio.sleep(1)
            await verify(b, uri, [shared_policy], original_values)
            require(
                request_json("DELETE", path)[0] == 409,
                "Box B lost its shared reference",
            )
        require(request_json("DELETE", path)[0] == 204, "owner deletion retry failed")
        assert listed_secret(identity["id"]) is None


def cloud_foreign_identity(owner):
    target = urlsplit(owner.url)
    profile_name = os.getenv("BOXLITE_E2E_FOREIGN_PROFILE")
    if (not profile_name or target.scheme != "https") and os.getenv(
        "BOXLITE_E2E_REQUIRE_IDENTITIES"
    ) != "1":
        pytest.skip("configure two profiles for a deployed HTTPS API")
    require(profile_name, "Cloud E2E requires a foreign profile")
    require(
        owner.auth == "api-key"
        and target.scheme == "https"
        and target.hostname
        and not (target.username or target.password or target.query or target.fragment),
        "Cloud E2E requires an HTTPS API-key profile",
    )
    profile = load_profile(profile_name, required=False)
    require(
        profile.get("url", "").rstrip("/") == owner.url.rstrip("/")
        and profile.get("api_key"),
        "the foreign profile needs an API key for the same HTTPS API",
    )
    foreign_key = profile["api_key"]
    foreign_prefix = discover_path_prefix(owner.url, foreign_key)
    require(
        foreign_prefix and owner.path_prefix and foreign_prefix != owner.path_prefix,
        "Cloud profiles must belong to different organizations",
    )
    scopes = {"write:boxes", "delete:boxes", "read:secrets"}
    identities = (
        ("owner", owner.token, scopes | {"write:secrets"}),
        ("foreign", foreign_key, scopes),
    )
    for label, key, required in identities:
        missing = required - api_key_permissions(owner.url, key)
        require(not missing, f"{label} profile is missing {', '.join(sorted(missing))}")
    return E2EAuthContext(
        "api-key", profile_name, owner.url, foreign_key, foreign_prefix
    )


def cloud_request(context, method, path, body=None):
    send = partial(request_json, context=context, follow_redirects=False, timeout=20)
    for attempt in range(2):
        try:
            return send(method, path, body)
        except (OSError, ValueError) as error:
            if method == "GET" and attempt == 0 and isinstance(error, OSError):
                continue
            kind = type(error).__name__
            raise AssertionError(f"Cloud API {method} failed ({kind})") from None


def expect_status(status, expected, operation):
    require(status == expected, f"{operation}: expected HTTP {expected}, got {status}")


def response_box_id(body):
    box_id = body.get("box_id") if isinstance(body, dict) else None
    require(
        isinstance(box_id, str) and re.fullmatch(r"[a-zA-Z0-9_-]+", box_id),
        "Box response is missing a valid Box ID",
    )
    return box_id


async def destroy_cloud_box(request, boxes_path, reference):
    # Look up the stable ID before DELETE can rename the Box.
    async with asyncio.timeout(45):
        status, body = await asyncio.to_thread(
            request, "GET", f"{boxes_path}/{reference}"
        )
        if status == 404:
            return
        expect_status(status, 200, "find Box for teardown")
        box_id = response_box_id(body)
        path = f"{boxes_path}/{box_id}"
        while True:
            status, error = await asyncio.to_thread(request, "DELETE", path)
            if status == 404:
                return
            message = str((error or {}).get("message", ""))
            invalid_state = status == 409 and (error or {}).get("code") == "invalid_state"
            if invalid_state and message == f"Box {box_id} is being deleted":
                break
            if (
                (invalid_state or status == 400)
                and "state change in progress" in message.lower()
            ):
                await asyncio.sleep(0.5)
                continue
            expect_status(status, 204, "destroy Box")
            break
        while True:
            status, _ = await asyncio.to_thread(request, "GET", path)
            if status == 404:
                return
            expect_status(status, 200, "wait for Box destruction")
            await asyncio.sleep(0.5)


def reserve_cloud_box(cleanup, request, boxes_path):
    name = e2e_box_name()
    cleanup.push_async_callback(destroy_cloud_box, request, boxes_path, name)
    return name


async def cleanup_cloud_secret(request, name):
    item = await asyncio.to_thread(listed_secret, name=name, request=request)
    if item is not None:
        path = f"/v1/secrets/{UUID(item['id'])}"
        await delete_after_destruction(path, request=request, timeout=45)


async def guest_request(
    box, url, expected, operation, *, headers=(), credential_env=None, body=None
):
    args = ["-s", "--proto", "=https", "--max-time", "55", "-w", "\n%{http_code}"]
    for header in headers:
        args.extend(("-H", header))
    if body is not None:
        args.extend(
            ("-H", "Content-Type: application/json", "--data-binary", json.dumps(body))
        )
    args.extend(("--", url))
    command = "curl"
    if credential_env:
        command = "sh"
        script = 'value=$(printenv "$1") && shift && exec curl -H "Authorization: Bearer $value" "$@"'
        args = ["-c", script, "e2e", credential_env, *args]
    execution = await box.exec(command, args, None)
    stdout, _ = await drain(execution)
    require(
        (await execution.wait()).exit_code == 0,
        f"{operation}: guest HTTPS request failed",
    )
    payload, _, code = stdout.rpartition("\n")
    require(re.fullmatch(r"[0-9]{3}", code), f"{operation}: guest HTTP status missing")
    expect_status(int(code), expected, operation)
    if expected in (200, 201):
        try:
            return json.loads(payload)
        except ValueError:
            raise AssertionError(f"{operation}: response is not JSON") from None
    return payload


async def read_child(box, url, child_id, credential_env):
    response = await guest_request(
        box,
        url,
        200,
        "read child with shared credential",
        credential_env=credential_env,
    )
    require(response_box_id(response) == child_id, "read returned the wrong Box")


async def create_cloud_box(rt, cleanup, request, boxes_path, spec):
    name = reserve_cloud_box(cleanup, request, boxes_path)
    body = with_bounded_lifetime({**spec, "name": name})
    status, created = await asyncio.to_thread(request, "POST", boxes_path, body)
    expect_status(status, 201, "create referring Box")
    return await rt.get(response_box_id(created))


@pytest.mark.e2e
async def test_named_secret_cloud(rt, image, e2e_auth):
    foreign = await asyncio.to_thread(cloud_foreign_identity, e2e_auth)
    owner_request = partial(cloud_request, e2e_auth)
    foreign_request = partial(cloud_request, foreign)
    boxes_path = e2e_auth.v1("boxes")
    expect_status(
        owner_request("GET", "/v1/secrets?pageSize=101")[0], 400, "secret page size 101"
    )

    suffix = secrets.token_hex(8)
    shared_name = f"e2e_shared_{suffix}"
    shared_value, private_value = e2e_auth.token, secrets.token_hex(32)
    originals = (shared_value, private_value)
    policy = {
        "name": shared_name,
        "hosts": [urlsplit(e2e_auth.url).hostname],
        "headers": {"Authorization": "Bearer {value}"},
        "placeholder": f"<E2E_SHARED_{suffix}>",
    }
    ref = {"secret": shared_name}
    credential_env = f"BOXLITE_SECRET_{shared_name.upper()}"

    async with AsyncExitStack() as cleanup:
        uri = await cleanup.enter_async_context(
            verdict_upstream(rt, image, private_value, name=e2e_box_name())
        )
        cleanup.push_async_callback(cleanup_cloud_secret, owner_request, shared_name)
        status, identity = owner_request(
            "POST", "/v1/secrets", {**policy, "value": shared_value}
        )
        expect_status(status, 201, "save organization secret")
        require(
            isinstance(identity, dict)
            and set(identity) == {"id", "name"}
            and identity["name"] == shared_name
            and isinstance(identity["id"], str),
            "secret creation must return exactly the ID and name",
        )
        secret_id = str(UUID(identity["id"]))
        secret_path = f"/v1/secrets/{secret_id}"
        require(
            listed_secret(secret_id, request=owner_request)
            == {"id": secret_id, **policy},
            "secret listing must preserve the saved policy and expose only metadata",
        )
        require(
            listed_secret(secret_id, name=shared_name, request=foreign_request) is None,
            "foreign organization can see the owner's secret",
        )
        foreign_path = foreign.v1("boxes")
        foreign_name = reserve_cloud_box(cleanup, foreign_request, foreign_path)
        foreign_spec = {"name": foreign_name, "image": image, "secrets": [ref]}
        status, error = foreign_request(
            "POST", foreign_path, with_bounded_lifetime(foreign_spec)
        )
        expect_status(status, 404, "foreign organization referencing the secret")
        require(shared_value not in json.dumps(error), "foreign create exposed secret material")
        require(
            (error or {}).get("message") == "Secret not found",
            "foreign create did not reject the secret name",
        )

        private_url = uri + "/private"
        inline = {
            "name": "private",
            "value": private_value,
            "hosts": [urlsplit(uri).hostname],
            "headers": {"X-Test-Private": "{value}"},
        }
        inline_probe = partial(
            guest_request,
            url=private_url,
            headers=(PREVIEW_HEADER, "X-Test-Private: dummy"),
        )
        shared_placeholder = {shared_name: policy["placeholder"]}
        mixed_placeholders = {
            **shared_placeholder,
            "private": "<BOXLITE_SECRET:private>",
        }
        spec_a = {"image": image, "auto_resume": False, "secrets": [inline, ref]}
        a = await create_cloud_box(rt, cleanup, owner_request, boxes_path, spec_a)
        for suffix in ("", "/usage"):
            status, _ = await asyncio.to_thread(foreign_request, "GET", f"{foreign_path}/{a.id}{suffix}")
            expect_status(status, 404, "foreign organization reading owner Box" + suffix)
        await verify_environment(a, mixed_placeholders, originals)
        await inline_probe(a, expected=204, operation="inline secret")
        await guest_request(
            a, private_url, 403, "inline no-header control", headers=(PREVIEW_HEADER,)
        )

        child_name = reserve_cloud_box(cleanup, owner_request, boxes_path)
        child_spec = {"name": child_name, "image": image, "secrets": []}
        boxes_url = e2e_auth.url_for(boxes_path)
        child = await guest_request(
            a,
            boxes_url,
            201,
            "create child with shared credential",
            credential_env=credential_env,
            body=with_bounded_lifetime(child_spec),
        )
        child_id = response_box_id(child)
        require(child.get("status") == "running", "new child Box was not running")
        child_box = await rt.get(child_id)
        await verify_environment(child_box, {}, originals)
        body = await inline_probe(child_box, expected=403, operation="child HTTPS")
        require(not body, "child HTTPS control returned an unexpected body")
        child_url = f"{boxes_url}/{child_id}"
        await read_child(a, child_url, child_id, credential_env)
        await guest_request(a, child_url, 401, "shared no-authorization control")

        await a.stop()
        await wait_for_box_state(rt, a.id, "stopped")
        deletion = partial(owner_request, "DELETE", secret_path)
        expect_status(deletion()[0], 409, "stopped A is the only reference")
        b = await create_cloud_box(
            rt, cleanup, owner_request, boxes_path, {"image": image, "secrets": [ref]}
        )
        await verify_environment(b, shared_placeholder, originals)
        await read_child(b, child_url, child_id, credential_env)

        await a.start()
        await wait_for_box_state(rt, a.id, "running")
        await verify_environment(a, mixed_placeholders, originals)
        await inline_probe(a, expected=204, operation="inline secret after restart")
        await read_child(a, child_url, child_id, credential_env)

        await destroy_cloud_box(owner_request, boxes_path, a.id)
        await read_child(b, child_url, child_id, credential_env)
        expect_status(deletion()[0], 409, "B is the last reference")
        await destroy_cloud_box(owner_request, boxes_path, b.id)
        await delete_after_destruction(secret_path, request=owner_request, timeout=30)
        expect_status(deletion()[0], 204, "repeat secret deletion")
        require(
            listed_secret(secret_id, request=owner_request) is None,
            "deleted secret ID is still listed",
        )
        await verify_environment(child_box, {}, originals)
