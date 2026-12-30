"""Check a Native cutover with the release identity and both live scaler replicas."""
import json
import os
from pathlib import Path
import re
from urllib.error import HTTPError

from infra import inspection, isolation
from release import candidate, iam_probe, scaler_iam
from release.discovery import require


def _images(client, runners):
    require(isolation.managed() and client.env == "ultra" and client.region == "us-east5"
            and client.project == isolation.PROJECT and client.project == candidate.ULTRA_PROJECT
            and os.environ["CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"] == "ultra-release" + isolation.DOMAIN,
            "managed ultra release identity required")
    project = candidate.match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", client.project)
    pins = {}
    for runner in runners:
        for kind in ("system_image", "data_image"):
            image = runner[kind]
            path = candidate.match(rf"projects/{re.escape(project)}/global/images/ultra-(?!mock-)[a-z0-9-]+",
                                   image["path"])
            identity = candidate.match("[1-9][0-9]{0,19}", image["id"])
            require(pins.setdefault(path, (kind, identity)) == (kind, identity), "conflicting image pin")
    require(len(pins) == len({i for _, i in pins.values()}), "non-unique image identity")
    return pins


def _release(client, pins):
    for path, (_, identity) in pins.items():
        row = client.gce("compute/v1/" + path, fields="id,status")
        require(row["id"] == identity and row["status"] == "READY", "unconfirmed image")


def check(client, runner, previous=None):
    """Return only redacted diagnostics. No impersonation of the workload on the operator machine."""
    reasons = []
    report = dict(status="UNKNOWN", reasons=reasons, images_checked=0, replicas_checked=0)
    stage = "IMAGE_SCOPE_INVALID"
    try:
        pins = _images(client, [runner] if previous is None else [runner, previous])
        stage = "RELEASE_IMAGE_UNCONFIRMED"
        _release(client, pins)
        report["images_checked"] = len(pins)
        stage = "SCALER_IDENTITY_UNCONFIRMED"
        cluster = inspection.cluster(client)
        before = scaler_iam.replicas(cluster)
        checks = {f"image_{i}": ("https://compute.googleapis.com/compute/v1/" + path + "/testIamPermissions",
                                 ["compute.images.get"]) for i, path in enumerate(pins)}
        script = Path(iam_probe.__file__).read_text()
        stage = "SCALER_IMAGE_PROBE_UNAVAILABLE"
        for name in sorted(before[-1]):
            raw = cluster.kube("exec", "-i", name, "-c", "autoscaler", "--", "python3", "-IB", "-",
                               json.dumps(checks), data=script, timeout=80)
            grants = json.loads(raw, object_pairs_hook=candidate.distinct)
            require(grants.keys() == checks.keys(), "incomplete permission reply")
            for key, (kind, _) in zip(checks, pins.values(), strict=True):
                code = "SCALER_" + kind.upper() + "_DENIED"
                if grants[key] != ["compute.images.get"] and code not in reasons:
                    reasons.append(code)
            report["replicas_checked"] += 1
        stage = "SCALER_IDENTITY_CHANGED"
        require(before == scaler_iam.replicas(cluster), "scaler identity changed")
        stage = "RELEASE_IMAGE_CHANGED"
        _release(client, pins)
        report["status"] = "BLOCKED" if reasons else "VERIFIED"
    except HTTPError as error:
        error.close()
        if error.code in (401, 403) and stage.startswith("RELEASE_"):
            stage = "RELEASE_IMAGE_DENIED"
            report["status"] = "BLOCKED"
        reasons.append(stage)
    except Exception:
        # Kubernetes and provider errors may embed private values.
        reasons.append(stage)
    return report
