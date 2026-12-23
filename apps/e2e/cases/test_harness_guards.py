"""Tests for the suite's own guards — no stage required.

These cover the guards that keep e2e runs from accumulating boxes in a
shared organization, both of which are otherwise invisible until they fail in
the way they are meant to prevent:

  * the lifetime this suite puts on every box it creates (`conftest`)
  * Box cleanup after partial startup, transient failures and pending state changes
  * claim recovery and safe disposal of the reserved platform domain
  * the rule that decides what `apps/e2e/sweep.py` deletes

Every case here is pure: no API, no box, no credential. They belong in this
directory anyway because they test this suite's code and must run wherever it
runs — a stage-only guard that nothing exercises is how the one-sided
lifecycle default (auto_stop=900 paired with auto_delete=600, which the SDK
rejects) got shipped in the first place.
"""
from __future__ import annotations

import asyncio
import json
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, call

import pytest
import test_checkpoints as checkpoint_case
import test_named_secret_lifecycle as secret_case
import test_subdomain as domains
from e2e_auth import E2EAuthContext
from network_fixtures import service_box
from conftest import (
    E2E_AUTO_DELETE_SECONDS,
    E2E_AUTO_STOP_SECONDS,
    E2E_BOX_NAME_PREFIX,
    bound_box_lifetime,
    e2e_box_name,
    wait_until_unlisted,
    with_bounded_lifetime,
)

import boxlite

sys.path.insert(0, str(Path(__file__).parents[1]))
import local as local_mod  # noqa: E402
import sweep as sweep_mod  # noqa: E402

NOW = datetime(2026, 9, 21, 12, 0, tzinfo=timezone.utc)


@pytest.fixture(autouse=True)
def verify_runner_saw_all_boxes():
    """Override the conftest guard for this file.

    That fixture takes `rt`, which resolves credentials and exits the session
    when there is no profile — reasonable for cases that drive a stage, and
    wrong here: these create no box, so there is nothing for it to verify and
    no reason to demand a stage to run them.
    """
    yield


def _box(name: str, *, idle_minutes: float, box_id: str = "abcdefghijkl") -> dict:
    return {
        "box_id": box_id,
        "name": name,
        "status": "stopped",
        "last_activity_at": (NOW - timedelta(minutes=idle_minutes)).isoformat(),
    }


# ─── the lifetime every created box carries ─────────────────────────────────


def test_lifetime_defaults_are_applied_when_the_caller_sets_neither():
    options = boxlite.BoxOptions(image="img")
    bound_box_lifetime(options)
    assert options.auto_stop == E2E_AUTO_STOP_SECONDS
    assert options.auto_delete == E2E_AUTO_DELETE_SECONDS


def test_checkpoint_lifetime_options_remain_inherited():
    options = boxlite.BoxOptions(checkpoint="saved")
    bound_box_lifetime(options)
    assert options.auto_stop is None
    assert options.auto_delete is None


@pytest.mark.asyncio
@pytest.mark.parametrize("probe_failed", [True, False])
async def test_secret_verifier_cleanup_deletes_once_on_failure(monkeypatch, probe_failed):
    owner = SimpleNamespace(url="https://example.test", token="test", v1=lambda _: "/boxes")
    runtime = SimpleNamespace(
        create=AsyncMock(return_value=SimpleNamespace(id="verifier")),
        get_info=AsyncMock(side_effect=[SimpleNamespace(id="verifier"), None]),
        remove=AsyncMock(),
    )
    monkeypatch.setattr(secret_case, "cloud_foreign_identity", lambda _: object())
    tunnel = SimpleNamespace(uri=lambda: "https://example.test")
    monkeypatch.setattr(secret_case, "prepare", AsyncMock(return_value=tunnel))
    control = SimpleNamespace(status=500 if probe_failed else 403, body=b"")
    monkeypatch.setattr(secret_case, "access", AsyncMock(return_value=control))
    replies = [(400, None)]  # Page size precondition.
    if not probe_failed:
        replies.extend([(500, None), (200, {"secrets": []})])
    expected_requests = len(replies)
    replies.append((404, None))  # A redundant teardown lookup would see absence.
    request = Mock(side_effect=replies)
    monkeypatch.setattr(secret_case, "cloud_request", request)
    failure = "verdict upstream" if probe_failed else "save organization secret"
    with pytest.raises(AssertionError, match=failure):
        await secret_case.test_named_secret_cloud(runtime, "image", owner)
    runtime.remove.assert_awaited_once_with("verifier", force=True)
    assert runtime.get_info.await_args_list == [call("verifier"), call("verifier")]
    assert request.call_count == expected_requests, "redundant REST teardown after SDK cleanup"


@pytest.mark.asyncio
async def test_secret_cleanup_retries_pending_delete_and_waits_for_absence():
    path = "/boxes/stable-id"
    request = Mock(side_effect=[
        (200, {"box_id": "stable-id"}),
        (409, {"code": "invalid_state", "message": "Box state change in progress"}),
        (204, None),
        (200, {"box_id": "stable-id"}),
        (404, None),
    ])
    await secret_case.destroy_cloud_box(request, "/boxes", "name")
    assert request.call_args_list == [
        call("GET", "/boxes/name"), call("DELETE", path), call("DELETE", path),
        call("GET", path), call("GET", path),
    ]


@pytest.mark.asyncio
async def test_secret_cleanup_polls_if_deletion_is_already_in_progress():
    request = Mock(side_effect=[
        (200, {"box_id": "stable-id"}),
        (409, {"code": "invalid_state", "message": "Box stable-id is being deleted"}),
        (200, {"box_id": "stable-id"}),
        (404, None),
    ])
    await secret_case.destroy_cloud_box(request, "/boxes", "name")
    assert request.call_args_list[1:] == [
        call("DELETE", "/boxes/stable-id"),
        call("GET", "/boxes/stable-id"),
        call("GET", "/boxes/stable-id"),
    ]


@pytest.mark.asyncio
async def test_secret_cleanup_preserves_unrelated_conflicts():
    request = Mock(side_effect=[
        (200, {"box_id": "stable-id"}),
        (409, {"code": "invalid_state", "message": "Box state change in progress"}),
        (409, {"code": "invalid_state", "message": "Box has an active session"}),
    ])
    with pytest.raises(AssertionError, match="destroy Box: expected HTTP 204, got 409"):
        await secret_case.destroy_cloud_box(request, "/boxes", "name")
    assert request.call_count == 3


@pytest.mark.asyncio
async def test_named_service_cleanup_handles_partial_creation_and_name_conflict():
    runtime = SimpleNamespace(
        create=AsyncMock(side_effect=[
            RuntimeError("lost reply"),
            boxlite.errors.AlreadyExistsError("taken"),
        ]),
        get_info=AsyncMock(side_effect=[SimpleNamespace(id="stable-id"), None]),
        remove=AsyncMock(),
    )
    with pytest.raises(RuntimeError, match="lost reply"):
        async with service_box(runtime, "image", name="owned"):
            pytest.fail("creation should fail")
    runtime.remove.assert_awaited_once_with("stable-id", force=True)
    with pytest.raises(boxlite.errors.AlreadyExistsError):
        async with service_box(runtime, "image", name="taken"):
            pytest.fail("creation should fail")
    assert runtime.get_info.await_args_list == [call("owned"), call("stable-id")]


@pytest.mark.asyncio
async def test_sdk_cleanup_only_polls_when_deletion_is_underway():
    from box_cleanup import remove_box

    box = SimpleNamespace(id="stable-id")
    runtime = SimpleNamespace(
        get_info=AsyncMock(side_effect=[box, box, None]),
        remove=AsyncMock(side_effect=boxlite.InvalidStateError("Box stable-id is being deleted")),
    )
    await remove_box(runtime, box.id)
    runtime.remove.assert_awaited_once_with(box.id, force=True)
    assert runtime.get_info.await_count == 3


@pytest.mark.asyncio
@pytest.mark.parametrize("busy_error", [boxlite.InvalidArgumentError, boxlite.InvalidStateError])
async def test_checkpoint_cleanup_waits_for_pending_stop_and_stable_id_deletion(busy_error):
    names = {}
    attempts = 0
    deleting = False
    gone = False
    deletion_reads = 0

    async def get_info(key):
        nonlocal gone, deletion_reads
        if key == names["copy"] or gone:
            return None
        if deleting:
            # Deletion admission renames the Box before it is destroyed.
            if key == names["source"]:
                return None
            assert key == "source-id"
            deletion_reads += 1
            if deletion_reads == 2:
                gone = True
                return None
        return SimpleNamespace(id="source-id")

    async def remove(key, force):
        nonlocal attempts, deleting
        assert key == "source-id" and force
        attempts += 1
        if attempts == 1:
            raise busy_error("Box state change in progress")
        deleting = True

    async def remove_checkpoint(key, force):
        assert key == names["archive"] and force
        assert gone, "Checkpoint cleanup preceded actual Box deletion"

    runtime = SimpleNamespace(
        get_info=get_info,
        remove=remove,
        checkpoints=SimpleNamespace(remove=AsyncMock(side_effect=remove_checkpoint)),
    )
    resources = checkpoint_case.checkpoint_resources.__wrapped__(runtime)
    created_names, owned = await anext(resources)
    names.update(created_names)
    owned.add(names["source"])
    with pytest.raises(StopAsyncIteration):
        await anext(resources)
    assert attempts == 2
    assert deletion_reads == 2
    runtime.checkpoints.remove.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize("blocked_operation", ["read", "remove", "deletion"])
async def test_checkpoint_cleanup_bounds_blocked_operations(monkeypatch, blocked_operation):
    monkeypatch.setattr(checkpoint_case, "LIFECYCLE_TIMEOUT_SECONDS", 0.01)
    names = {}
    accepted = False
    blocked = asyncio.Event()

    async def get_info(key):
        if key == names["copy"]:
            return None
        if blocked_operation == "read" or accepted:
            await blocked.wait()
        return SimpleNamespace(id="source-id")

    async def remove(key, force):
        nonlocal accepted
        if blocked_operation == "remove":
            await blocked.wait()
        accepted = True

    runtime = SimpleNamespace(
        get_info=get_info,
        remove=remove,
        checkpoints=SimpleNamespace(remove=AsyncMock()),
    )
    resources = checkpoint_case.checkpoint_resources.__wrapped__(runtime)
    created_names, owned = await anext(resources)
    names.update(created_names)
    owned.add(names["source"])
    with pytest.raises(AssertionError, match="Checkpoint E2E cleanup failed"):
        await asyncio.wait_for(anext(resources), timeout=1)
    runtime.checkpoints.remove.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize("error_type", [boxlite.InvalidArgumentError, boxlite.InvalidStateError])
async def test_checkpoint_cleanup_preserves_unrelated_errors(error_type):
    names = {}

    async def get_info(key):
        if key == names["source"]:
            return None
        return SimpleNamespace(id="owned-id")

    runtime = SimpleNamespace(
        get_info=get_info,
        remove=AsyncMock(side_effect=[
            boxlite.InvalidArgumentError("Box state change in progress"),
            error_type("permission denied"),
        ]),
        checkpoints=SimpleNamespace(remove=AsyncMock()),
    )
    resources = checkpoint_case.checkpoint_resources.__wrapped__(runtime)
    created_names, owned = await anext(resources)
    names.update(created_names)
    owned.add(names["copy"])
    with pytest.raises(AssertionError, match="permission denied"):
        await anext(resources)
    # One busy-state retry, then one unrelated error; cleanup must still continue.
    assert runtime.remove.await_count == 2
    runtime.checkpoints.remove.assert_awaited_once_with(names["archive"], force=True)


@pytest.mark.parametrize("field", ["auto_stop", "auto_delete"])
def test_one_stated_window_leaves_the_other_alone(field):
    """Half a policy from the caller must not be completed with half of ours.

    `auto_delete` must be 0 or greater than `auto_stop`
    (src/boxlite/src/runtime/types.rs:299). Pairing a caller's auto_stop=900
    with our auto_delete=600 is rejected by the SDK, so the case would fail
    inside its own harness rather than on the behaviour under test.
    """
    options = boxlite.BoxOptions(image="img", **{field: 900})
    bound_box_lifetime(options)
    assert getattr(options, field) == 900
    other = "auto_delete" if field == "auto_stop" else "auto_stop"
    assert getattr(options, other) is None


def test_hand_built_body_keeps_the_window_it_states():
    """The stated value survives; the other side is still filled.

    The SDK's ordering rule does not reach a hand-built body, and the server
    accepts the pair, so completing it is what keeps the box bounded — this is
    the body of a case testing a *rejected* auto_stop, and a 4xx is not proof
    that no box was created.
    """
    body = with_bounded_lifetime({"image": "img", "auto_stop": 59})
    assert body["auto_stop"] == 59
    assert body["auto_delete"] == E2E_AUTO_DELETE_SECONDS


def test_hand_built_body_without_windows_gets_the_pair():
    body = with_bounded_lifetime({"image": "img"})
    assert body["auto_stop"] == E2E_AUTO_STOP_SECONDS
    assert body["auto_delete"] == E2E_AUTO_DELETE_SECONDS


def test_hand_built_body_is_named_for_the_sweep():
    """Both doors have to produce a sweepable name, not just the SDK one."""
    body = with_bounded_lifetime({"image": "img"})
    assert body["name"].startswith(sweep_mod.DEFAULT_NAME_PREFIX)


def test_hand_built_body_keeps_a_name_it_chose():
    body = with_bounded_lifetime({"image": "img", "name": "chosen"})
    assert body["name"] == "chosen"


# ─── what the sweep is allowed to delete ────────────────────────────────────


def test_sweep_selects_this_suite_s_stale_boxes():
    ours = _box(f"{E2E_BOX_NAME_PREFIX}deadbeef", idle_minutes=2000)
    stale, skipped = sweep_mod.select_stale([ours], NOW, 1440, E2E_BOX_NAME_PREFIX)
    assert [box for box, _ in stale] == [ours]
    assert skipped == 0


def test_sweep_leaves_a_stale_box_that_is_not_ours():
    """The case that made the prefix necessary.

    A report against dev listed `pol599-repro` and four siblings — someone's
    investigation, idle for a day, indistinguishable from a stranded box by
    age alone.
    """
    theirs = _box("pol599-repro", idle_minutes=2000)
    stale, skipped = sweep_mod.select_stale([theirs], NOW, 1440, E2E_BOX_NAME_PREFIX)
    assert stale == []
    assert skipped == 1


def test_any_name_sweeps_regardless_of_who_made_it():
    theirs = _box("pol599-repro", idle_minutes=2000)
    stale, skipped = sweep_mod.select_stale([theirs], NOW, 1440, None)
    assert [box for box, _ in stale] == [theirs]
    assert skipped == 0


def test_the_sweep_default_selects_the_names_this_suite_creates():
    """Close the loop between the two sides, which are separate literals.

    `conftest.E2E_BOX_NAME_PREFIX` names the boxes; `sweep.DEFAULT_NAME_PREFIX`
    is what CI deletes by, since the workflow passes no `--name-prefix`. They
    cannot be one constant — sweep.py runs before the `boxlite` wheel is
    installed and so must not import this package — so the agreement is
    asserted here instead of promised in a comment. Drift on either side makes
    CI's sweep match nothing and brings the quota exhaustion back.
    """
    name = e2e_box_name()
    assert name.startswith(sweep_mod.DEFAULT_NAME_PREFIX), (
        f"the suite names boxes {name!r}, which the sweep's default "
        f"{sweep_mod.DEFAULT_NAME_PREFIX!r} would not select"
    )
    stale, skipped = sweep_mod.select_stale(
        [_box(name, idle_minutes=2000)], NOW, 1440, sweep_mod.DEFAULT_NAME_PREFIX
    )
    assert len(stale) == 1 and skipped == 0


def test_a_box_inside_the_window_is_never_selected():
    fresh = _box(f"{E2E_BOX_NAME_PREFIX}deadbeef", idle_minutes=10)
    stale, skipped = sweep_mod.select_stale([fresh], NOW, 1440, E2E_BOX_NAME_PREFIX)
    assert stale == []
    assert skipped == 0


def test_a_box_with_no_timestamps_is_skipped():
    undated = {"box_id": "abcdefghijkl", "name": f"{E2E_BOX_NAME_PREFIX}x"}
    stale, skipped = sweep_mod.select_stale([undated], NOW, 1440, E2E_BOX_NAME_PREFIX)
    assert stale == []
    assert skipped == 0


# ─── a delete is not done until the box is gone ─────────────────────────────


class _StubContext:
    """Stands in for the auth context so no credential is needed."""

    def v1(self, path: str) -> str:
        return f"/v1/{path}"


class _FakeClock:
    """Advances ten seconds per reading, so the settle loop is bounded and
    deterministic instead of spinning against the wall clock."""

    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        self.now += 10.0
        return self.now


@pytest.fixture
def offline_sweep(monkeypatch):
    """Point the sweep's IO and clock at stubs; yield a call recorder."""
    calls: list[str] = []
    clock = _FakeClock()
    monkeypatch.setattr(sweep_mod, "auth_context", _StubContext)
    monkeypatch.setattr(sweep_mod, "DELETE_SETTLE_SECONDS", 30)
    monkeypatch.setattr(sweep_mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(sweep_mod.time, "sleep", lambda _seconds: None)
    return calls


def test_sweep_reads_every_inventory_page(monkeypatch, offline_sweep):
    replies = iter([
        (200, {"boxes": [{"box_id": "first"}], "next_page_token": "cursor+/="}),
        (200, {"boxes": [{"box_id": "last"}]}),
    ])

    def request_json(method, path):
        offline_sweep.append(path)
        return next(replies)

    monkeypatch.setattr(sweep_mod, "request_json", request_json)
    assert [box["box_id"] for box in sweep_mod._list_boxes()] == ["first", "last"]
    assert offline_sweep == ["/v1/boxes", "/v1/boxes?pageToken=cursor%2B%2F%3D"]


def test_sweep_refuses_partial_inventory(monkeypatch, offline_sweep):
    replies = iter([
        (200, {"boxes": [{"box_id": "first"}], "next_page_token": "next"}),
        (503, {"message": "unavailable"}),
    ])
    monkeypatch.setattr(sweep_mod, "request_json", lambda *args: next(replies))
    with pytest.raises(SystemExit, match="HTTP 503"):
        sweep_mod._list_boxes()


def test_waiting_ends_when_the_box_reports_not_found(monkeypatch, offline_sweep):
    replies = iter([(200, None), (404, None)])

    def request_json(method, path, *args, **kwargs):
        offline_sweep.append(path)
        return next(replies)

    monkeypatch.setattr(sweep_mod, "request_json", request_json)
    assert sweep_mod._wait_until_gone(["abcdefghijkl"]) == []
    assert offline_sweep == ["/v1/boxes/abcdefghijkl", "/v1/boxes/abcdefghijkl"]


def test_a_transport_error_is_not_read_as_gone(monkeypatch, offline_sweep):
    """A stage mid-deploy raises rather than answering.

    `request_json` lets urllib's URLError out instead of returning a status,
    and that is exactly the moment this loop exists for, so it has to keep
    polling rather than abort.
    """
    import urllib.error

    def request_json(method, path, *args, **kwargs):
        offline_sweep.append(path)
        raise urllib.error.URLError("connection reset")

    monkeypatch.setattr(sweep_mod, "request_json", request_json)
    assert sweep_mod._wait_until_gone(["abcdefghijkl"]) == ["abcdefghijkl"]
    assert offline_sweep, "the settle loop never asked the control plane"


def test_a_transient_error_is_not_read_as_gone(monkeypatch, offline_sweep):
    """A 5xx says nothing about the box; only a 404 does.

    Treating every non-200 as gone let one bad response produce the premature
    "quota is free" claim this polling exists to prevent.
    """

    def request_json(method, path, *args, **kwargs):
        offline_sweep.append(path)
        return (503, None)

    monkeypatch.setattr(sweep_mod, "request_json", request_json)
    assert sweep_mod._wait_until_gone(["abcdefghijkl"]) == ["abcdefghijkl"]
    assert offline_sweep, "the settle loop never asked the control plane"


class _SettlingRuntime:
    """A runtime whose `list_info` keeps a removed box for a few reads.

    That is what a cloud stage does: the API answers the force remove before
    the runner has destroyed the box, so the box stays listed until the next
    reconcile marks it destroyed.
    """

    def __init__(self, box_id: str, listed_reads: int | None):
        self._box_id = box_id
        self._listed_reads = listed_reads
        self.reads = 0

    async def list_info(self):
        self.reads += 1
        if self._listed_reads is None or self.reads <= self._listed_reads:
            return [type("Info", (), {"id": self._box_id})()]
        return []


async def test_a_removed_box_still_listed_during_teardown_is_not_a_leak():
    rt = _SettlingRuntime("abcdefghijkl", listed_reads=2)
    assert await wait_until_unlisted(rt, ["abcdefghijkl"], timeout=5, interval=0) == []
    assert rt.reads == 3


async def test_a_box_still_listed_after_the_settle_window_is_a_leak():
    rt = _SettlingRuntime("abcdefghijkl", listed_reads=None)
    leaked = await wait_until_unlisted(rt, ["abcdefghijkl", "mnopqrstuvwx"], timeout=0.05, interval=0.01)
    assert leaked == ["abcdefghijkl"]


class _FailingListRuntime:
    async def list_info(self):
        raise RuntimeError("list failed")


async def test_a_list_error_is_not_read_as_unlisted():
    with pytest.raises(RuntimeError, match="list failed"):
        await wait_until_unlisted(_FailingListRuntime(), ["abcdefghijkl"], timeout=5, interval=0)


@pytest.mark.asyncio
async def test_shared_box_retries_network_and_confirms_deletion():
    from boxlite.errors import NetworkError
    from conftest import box

    owned = SimpleNamespace(id="owned")
    runtime = SimpleNamespace(
        create=AsyncMock(return_value=owned),
        remove=AsyncMock(side_effect=[NetworkError("offline"), None]),
        get_info=AsyncMock(side_effect=[owned, owned, None]),
    )
    fixture = box.__wrapped__(runtime, "alpine")
    await anext(fixture)
    with pytest.raises(StopAsyncIteration):
        await anext(fixture)
    assert runtime.remove.await_count == 2
    runtime.remove.assert_awaited_with(owned.id, force=True)
    assert runtime.get_info.await_count == 3
    runtime.get_info.assert_awaited_with(owned.id)


@pytest.mark.asyncio
async def test_shared_box_reports_permanent_delete_error():
    from conftest import box

    owned = SimpleNamespace(id="owned")
    runtime = SimpleNamespace(
        create=AsyncMock(return_value=owned),
        get_info=AsyncMock(return_value=owned),
        remove=AsyncMock(side_effect=boxlite.InvalidArgumentError("denied")),
    )
    fixture = box.__wrapped__(runtime, "alpine")
    await anext(fixture)
    with pytest.raises(boxlite.InvalidArgumentError, match="denied"):
        await anext(fixture)
    runtime.remove.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize("kind", ["simple", "code"])
async def test_partial_start_removes_created_box(kind, tmp_path):
    import test_box_management as management

    owned = AsyncMock()
    owned.id = "partial"
    owned.__aenter__.side_effect = RuntimeError("startup failed")
    runtime = SimpleNamespace(
        create=AsyncMock(return_value=owned),
        get_info=AsyncMock(side_effect=[owned, None]),
        remove=AsyncMock(),
    )
    with pytest.raises(RuntimeError, match="startup failed"):
        if kind == "simple":
            await management.test_simplebox_explicit_lifecycle(runtime, "alpine")
        else:
            await management.test_codebox_script_reads_guest_file(runtime, tmp_path)
    runtime.remove.assert_awaited_once_with(owned.id, force=True)
    name = runtime.create.await_args.kwargs["name"]
    assert name.startswith(E2E_BOX_NAME_PREFIX)
    assert runtime.get_info.await_args_list[0].args == (name,)
    runtime.get_info.assert_awaited_with(owned.id)


@pytest.mark.asyncio
async def test_shared_box_bounds_persistent_network_failure():
    from boxlite.errors import NetworkError
    from conftest import box

    owned = SimpleNamespace(id="owned")
    runtime = SimpleNamespace(
        create=AsyncMock(return_value=owned),
        get_info=AsyncMock(return_value=owned),
        remove=AsyncMock(side_effect=NetworkError("offline")),
    )
    fixture = box.__wrapped__(runtime, "alpine")
    await anext(fixture)
    with pytest.raises(NetworkError, match="offline"):
        await anext(fixture)
    assert runtime.remove.await_count == 3


@pytest.mark.asyncio
async def test_start_conflict_leaves_existing_box_alone():
    import test_box_management as management
    from boxlite.errors import AlreadyExistsError

    runtime = SimpleNamespace(
        create=AsyncMock(side_effect=AlreadyExistsError("name taken")),
        get_info=AsyncMock(return_value=SimpleNamespace(id="another-box")),
        remove=AsyncMock(),
    )
    with pytest.raises(AlreadyExistsError):
        await management.test_simplebox_explicit_lifecycle(runtime, "alpine")
    runtime.remove.assert_not_awaited()


@pytest.fixture
def domain_probe(monkeypatch):
    ctx = E2EAuthContext("api-key", "test", "https://example.test", "fake", "org")
    hostname = "test-65535.example.test"
    domain = dict(hostname=hostname, url=f"https://{hostname}", target=None)
    listed = dict(domain, kind="platform")

    def reply(status, body=None):
        return SimpleNamespace(status=status, body=json.dumps(body).encode())

    def inventory(*entries):
        return reply(200, dict(domain_suffix="example.test", domains=entries,
                               used=len(entries), remaining=1 - len(entries)))

    api, delete = AsyncMock(), AsyncMock(return_value=reply(204))
    monkeypatch.setattr(domains, "api", api)
    monkeypatch.setattr(domains, "http", delete)
    return SimpleNamespace(ctx=ctx, api=api, delete=delete, inventory=inventory,
                           empty=inventory(), held=inventory(listed), listed=listed,
                           claim=reply(201, domain), reply=reply)


async def test_lost_claim_response_reconciles_delayed_domain(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, TimeoutError("claim lost"), p.empty, p.held, p.empty]
    with pytest.raises(TimeoutError, match="claim lost"):
        await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_awaited_once_with(
        "https://example.test/organizations/org/managed-domains/test-65535.example.test",
        "DELETE", p.ctx.auth_headers(),
    )
    assert [c.args[1] for c in p.api.await_args_list] == ["GET", "POST", "GET", "GET", "GET"]


async def test_domain_cleanup_rechecks_ownership_after_transient_errors(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, p.claim, p.held, p.reply(503), p.held, p.held, p.empty]
    p.delete.side_effect = [ConnectionResetError(), p.reply(204)]
    await domains.test_domain_first_claim(p.ctx)
    assert p.delete.await_count == 2
    assert p.api.await_count == 7


async def test_lost_domain_delete_response_checks_absence_before_retry(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, p.claim, p.held, p.held, p.empty]
    p.delete.side_effect = TimeoutError("delete lost")
    await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_awaited_once()


@pytest.mark.parametrize("change", [{"target": {"type": "box"}}, {"kind": "custom"}])
async def test_domain_cleanup_refuses_changed_domain(domain_probe, change):
    p = domain_probe
    p.api.side_effect = [p.empty, p.claim, p.held, p.inventory(p.listed | change)]
    with pytest.raises(AssertionError, match="refusing to delete"):
        await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_not_awaited()


async def test_domain_cleanup_bounds_transient_failures(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, p.claim, p.held] + [p.held] * 6
    p.delete.return_value = p.reply(503)
    with pytest.raises(AssertionError, match="503"):
        await domains.test_domain_first_claim(p.ctx)
    assert 1 < p.delete.await_count <= 5


async def test_domain_claim_preserves_existing_name(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.held]
    with pytest.raises(pytest.skip.Exception, match="already held"):
        await domains.test_domain_first_claim(p.ctx)
    p.api.assert_awaited_once()
    p.delete.assert_not_awaited()


async def test_claim_server_error_still_releases_domain(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, p.reply(502), p.held, p.empty]
    with pytest.raises(AssertionError, match="502"):
        await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_awaited_once()


async def test_domain_cleanup_waits_for_quota_without_repeating_delete(domain_probe):
    p = domain_probe
    stale = p.reply(200, dict(domains=[], used=1, remaining=0))
    p.api.side_effect = [p.empty, p.claim, p.held, p.held, stale, p.empty]
    await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_awaited_once()
    assert p.api.await_count == 6


async def test_domain_cleanup_surfaces_forbidden_delete(domain_probe):
    p = domain_probe
    p.api.side_effect = [p.empty, p.claim, p.held, p.held]
    p.delete.return_value = p.reply(403)
    with pytest.raises(AssertionError, match="403"):
        await domains.test_domain_first_claim(p.ctx)
    p.delete.assert_awaited_once()


# ─── local.py memory checkpoint environment resolution ───────────────────────


def test_resolve_memory_checkpoint_env_matrix(tmp_path):
    default_k = tmp_path / "target/vmm/boot/x86_64/vmlinux"
    default_k.parent.mkdir(parents=True)
    default_k.write_bytes(b"default")
    vmm_k, bx_k = tmp_path / "vmm", tmp_path / "boxlite"
    vmm_k.write_bytes(b"vmm")
    bx_k.write_bytes(b"boxlite")
    dir_k = tmp_path / "dir"
    dir_k.mkdir()
    empty = tmp_path / "empty"
    empty.mkdir()

    # Default kernel enables native full memory checkpoints on linux/x86_64.
    assert local_mod.resolve_memory_checkpoint_env({}, platform_name="linux", machine="x86_64", root=tmp_path) == {
        "MEMORY_CHECKPOINTS_ENABLED": "true",
        "BOXLITE_VMM": "native",
        "BOXLITE_KERNEL_PATH": str(default_k.resolve()),
        "BOXLITE_E2E_REQUIRE_MEMORY_CHECKPOINTS": "1",
    }
    # Precedence order skips unreadable/non-file entries.
    assert local_mod.resolve_memory_checkpoint_env(
        {"BOXLITE_KERNEL_PATH": str(bx_k), "VMM_KERNEL": str(vmm_k)},
        platform_name="linux", machine="amd64", root=tmp_path,
    )["BOXLITE_KERNEL_PATH"] == str(bx_k.resolve())
    assert local_mod.resolve_memory_checkpoint_env(
        {"BOXLITE_KERNEL_PATH": str(dir_k), "VMM_KERNEL": str(vmm_k)},
        platform_name="linux", machine="x86_64", root=tmp_path,
    )["BOXLITE_KERNEL_PATH"] == str(vmm_k.resolve())
    # Missing kernel or non-linux/x86_64 falls back to disabled + libkrun by default.
    disabled = {"MEMORY_CHECKPOINTS_ENABLED": "false", "BOXLITE_VMM": "libkrun"}
    assert local_mod.resolve_memory_checkpoint_env({}, platform_name="linux", machine="x86_64", root=empty) == disabled
    assert local_mod.resolve_memory_checkpoint_env(
        {"BOXLITE_KERNEL_PATH": str(bx_k)}, platform_name="darwin", machine="arm64", root=tmp_path,
    ) == disabled
    # Explicit disable respects requested VMM and keeps resolved kernel for native.
    for overrides, expected in [
        ({"BOXLITE_VMM": "libkrun"}, disabled),
        ({"MEMORY_CHECKPOINTS_ENABLED": "false"}, disabled),
        (
            {"BOXLITE_VMM": "native", "MEMORY_CHECKPOINTS_ENABLED": "false"},
            {"MEMORY_CHECKPOINTS_ENABLED": "false", "BOXLITE_VMM": "native", "BOXLITE_KERNEL_PATH": str(bx_k.resolve())},
        ),
    ]:
        assert local_mod.resolve_memory_checkpoint_env(
            {"BOXLITE_KERNEL_PATH": str(bx_k), **overrides}, platform_name="linux", machine="x86_64", root=tmp_path,
        ) == expected
    # Explicit native without kernel fails fast for start paths, never for down/status.
    with pytest.raises(local_mod.Failure, match="make vmm:boot"):
        local_mod.resolve_memory_checkpoint_env({"BOXLITE_VMM": "native"}, platform_name="linux", machine="x86_64", root=empty)
    assert local_mod.resolve_memory_checkpoint_env(
        {"BOXLITE_VMM": "native"}, platform_name="linux", machine="x86_64", root=empty, require_native_kernel=False,
    ) == {"MEMORY_CHECKPOINTS_ENABLED": "false", "BOXLITE_VMM": "native"}


def test_local_down_and_status_do_not_require_native_kernel(monkeypatch, tmp_path):
    monkeypatch.setattr(local_mod, "ROOT", tmp_path)
    monkeypatch.setattr(local_mod, "STATE", tmp_path / "state")
    monkeypatch.setenv("BOXLITE_VMM", "native")
    monkeypatch.delenv("BOXLITE_KERNEL_PATH", raising=False)
    monkeypatch.delenv("VMM_KERNEL", raising=False)
    called = []
    monkeypatch.setattr(local_mod, "stack_lock", lambda **_kw: __import__("contextlib").nullcontext())
    monkeypatch.setattr(local_mod, "down", lambda env: called.append(("down", env["BOXLITE_VMM"])))
    monkeypatch.setattr(local_mod, "status", lambda env: called.append(("status", env["BOXLITE_VMM"])))
    assert local_mod.main(["down"]) == 0
    assert local_mod.main(["status"]) == 0
    assert called == [("down", "native"), ("status", "native")]


@pytest.mark.asyncio
@pytest.mark.parametrize("reply", [(401, None), (403, None), (200, [{"id": "r1"}]), (200, [{"id": "r1", "capabilities": ["memory_checkpoint"]}])])
async def test_assert_runner_has_capability_accepts_allowed_responses(monkeypatch, reply):
    monkeypatch.setattr(checkpoint_case, "request_json", lambda *_args: reply)
    await checkpoint_case.assert_runner_has_capability("r1", "memory_checkpoint")


@pytest.mark.asyncio
async def test_assert_runner_has_capability_rejects_missing_capability(monkeypatch):
    monkeypatch.setattr(checkpoint_case, "request_json", lambda *_args: (200, [{"id": "r1", "capabilities": None}]))
    with pytest.raises(AssertionError, match="missing capability 'memory_checkpoint'"):
        await checkpoint_case.assert_runner_has_capability("r1", "memory_checkpoint")
