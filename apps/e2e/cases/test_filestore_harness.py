"""Exercise Filestore prerequisites without credentials or a running stack."""

from unittest.mock import Mock

import pytest

import test_filestore as cases

DISABLED = {
    "code": "unsupported",
    "message": "Filestore volumes are not supported in this deployment",
}


@pytest.fixture(autouse=True)
def verify_runner_saw_all_boxes(monkeypatch):
    # This module only simulates REST responses, never a real Box.
    monkeypatch.delenv("FILESTORE_LOCAL_MOCK", raising=False)
    monkeypatch.delenv("FILESTORE_E2E_INSTANCE", raising=False)
    monkeypatch.setattr(cases, "STAGE_IS_REMOTE", True)
    monkeypatch.setattr(cases, "auth_context", lambda: Mock(v1=lambda path: path))


@pytest.mark.parametrize("refusal", [
    (501, DISABLED),
    (503, {"message": "Filestore is not configured"}),
])
def test_cloud_skip_does_not_delete_absent_probe(monkeypatch, refusal):
    request = Mock(return_value=refusal)
    monkeypatch.setattr(cases, "request_json", request)
    with pytest.raises(pytest.skip.Exception):
        cases.filestore_instance.__wrapped__()
    assert request.call_count == 1
    assert request.call_args.args[:2] == ("POST", "volumes")


@pytest.mark.parametrize("remote,mock,body", [
    (False, "false", DISABLED),
    (True, "true", DISABLED),
    (True, "false", {**DISABLED, "message": "Other operation not supported"}),
    (True, "false", {**DISABLED, "code": "internal"}),
])
def test_unexpected_501_fails(monkeypatch, remote, mock, body):
    monkeypatch.setenv("FILESTORE_LOCAL_MOCK", mock)
    with pytest.raises(AssertionError, match="HTTP 501"):
        cases.check_filestore_create(501, body, remote=remote)


def test_failed_box_post_still_cleans_up(monkeypatch):
    volume = {"id": "vol", "storage_backend": "performance", "instance": "fs", "state": "ready"}
    request = Mock(side_effect=[(201, volume), (400, {}), (204, None), (204, None)])
    monkeypatch.setattr(cases, "request_json", request)
    with pytest.raises(AssertionError, match="probe box create failed"):
        cases.filestore_instance.__wrapped__()
    _, create, delete_box, delete_volume = request.call_args_list
    assert delete_box.args == ("DELETE", f"boxes/{create.args[2]['name']}?force=true")
    assert delete_volume.args == ("DELETE", "volumes/vol?force=true")


def test_mount_check_requires_one_hard_nfs41_mount(monkeypatch):
    root = "1 0 8:1 / / rw - ext4 /dev/root rw\n"
    mount = f"42 1 0:5 / {cases.LOCAL_MOUNT} rw shared:9 - nfs4 127.0.0.1:/boxlite rw,vers=4.1,hard\n"
    table = Mock(return_value=root)
    monkeypatch.setattr(cases, "Path", Mock(return_value=Mock(read_text=table)))
    assert cases._runner_mount_id() is None
    table.return_value = root + mount
    assert cases._runner_mount_id() == "42"
    for invalid in [mount * 2, mount.replace("hard", "soft"), mount.replace("4.1", "4.2")]:
        table.return_value = root + invalid
        with pytest.raises(AssertionError):
            cases._runner_mount_id()
