"""Filestore prerequisites shared by the lifecycle and mount cases."""

import json
import os

import pytest

UNKNOWN_INSTANCE_MARKER = "unknown Filestore instance"


def check_filestore_create(status: int, body: dict | None, *, remote: bool) -> None:
    local = os.getenv("FILESTORE_LOCAL_MOCK", "").strip() == "true"
    requested = os.getenv("FILESTORE_E2E_INSTANCE")
    if (
        remote and not local and status == 501 and isinstance(body, dict)
        and body.get("code") == "unsupported"
        and body.get("message") == "Filestore volumes are not supported in this deployment"
    ):
        pytest.skip(body["message"])
    if not local and status in (400, 503):
        detail = json.dumps(body)
        if (
            "Filestore is not configured" in detail
            or UNKNOWN_INSTANCE_MARKER in detail
            or ("Filestore instance" in detail and "was not found" in detail)
        ):
            pytest.skip(
                f"Filestore instance {requested or 'auto-assignment'} unavailable: {detail}"
            )

    assert status in (200, 201) and body and body.get("id"), (
        f"Filestore volume create failed: HTTP {status}: {body}"
    )
    assert body.get("storage_backend") == "performance", body
    assert body.get("state") == "ready" and body.get("instance"), body
    if local:
        assert body["instance"] == "local-ganesha", body
    if requested:
        assert body["instance"] == requested, body
