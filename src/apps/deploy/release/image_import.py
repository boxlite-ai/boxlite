"""Single-submit ultra image imports with immutable source and operation proofs."""
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import uuid
from urllib.error import HTTPError

from release import candidate, runner_clients

FEATURES = {"UEFI_COMPATIBLE", "GVNIC"}


def location(registry):
    return candidate.match(r"[a-z]+-[a-z]+[0-9]+", registry.split("-docker.pkg.dev/")[0])


def check_image(image, project, name, identifier, region, system):
    target = f"projects/{project}/global/images/{name}"
    candidate.match(r"[1-9][0-9]*", identifier)
    if (image.get("name") != name or image.get("id") != identifier or image.get("status") != "READY"
            or not image.get("selfLink", "").endswith("/" + target)
            or image.get("storageLocations") != [region]):
        raise ValueError("unexpected imported image identity, location or state")
    if system and not FEATURES <= {x["type"] for x in image.get("guestOsFeatures", [])}:
        raise ValueError("missing UEFI or gVNIC feature")
    return dict(path=target, id=identifier)


def _save(path, value):
    # A claim surviving a crash authorizes inspection only, never another POST.
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as out:
        json.dump(value, out)
        out.flush()
        os.fsync(out.fileno())
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def _generation(execute, uri):
    result = execute("gcloud", "storage", "objects", "describe", uri, "--raw",
                     "--format=value(generation)", stdout=subprocess.PIPE)
    return candidate.match(r"[1-9][0-9]*", result.stdout.strip())


def _verify_source(execute, uri, checksum):
    revision = _generation(execute, uri)
    with tempfile.TemporaryDirectory() as tmp:
        copy = Path(tmp) / "source.tar.gz"
        execute("gcloud", "storage", "cp", f"{uri}#{revision}", copy)
        if candidate.digest(copy) != checksum or _generation(execute, uri) != revision:
            raise ValueError("image source changed")
    return revision


def _operation(op, claim):
    if (op.get("operationType") != "insert" or op.get("clientOperationId") != claim["request"]
            or not op.get("targetLink", "").endswith("/" + claim["target"])):
        raise ValueError("unexpected image operation")
    return candidate.match(r"[a-zA-Z0-9-]+", op["name"])


def _finish(get, claim, op, receipt):
    # A lost POST response is resolved by request ID, never by image name.
    if op is None:
        found = get("operations", filter=f'clientOperationId = "{claim["request"]}"')
        if len(found.get("items", [])) != 1 or found.get("nextPageToken"):
            raise RuntimeError("image submission unresolved")
        op = found["items"][0]
    operation = _operation(op, claim)
    _save(receipt, dict(request=claim["request"], operation=operation))
    deadline = time.monotonic() + 1800
    while op["status"] in ("PENDING", "RUNNING") and time.monotonic() < deadline:
        time.sleep(3)
        op = get("operations/" + operation)
        if _operation(op, claim) != operation:
            raise ValueError("image operation changed")
    if op["status"] != "DONE" or op.get("error") or op.get("httpErrorStatusCode"):
        raise RuntimeError("image import failed or timed out")
    return candidate.match(r"[1-9][0-9]*", op.get("targetId"))


def publish(archive, project, name, uri, region, folder, execute, upload):
    """Guard both the Linux builder and the separate packed-disk publisher."""
    checksum = candidate.digest(archive)

    def transfer():
        try:
            upload(archive, uri)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            # The upload might have completed. Require exact content before proceeding.
            pass
        return _verify_source(execute, uri, checksum)

    return import_verified(project, name, uri, region, folder, execute, checksum, transfer)


def import_verified(project, name, uri, region, folder, execute, checksum, transfer):
    """Claim the upload before transfer and pin the verified generation before insert."""
    if (project != candidate.ULTRA_PROJECT or not re.fullmatch(r"ultra-runner-(next(?:-pkg1)?|data)-[a-f0-9]{20}", name)
            or not re.fullmatch(r"gs://ultra-(?!mock-)[a-z0-9-]+/releases/[a-zA-Z0-9.-]+/" + name + r"\.tar\.gz", uri)):
        raise ValueError("unexpected ultra image destination")
    candidate.match(r"[a-z]+-[a-z]+[0-9]+", region)
    source = "https://storage.googleapis.com/" + uri.removeprefix("gs://")
    target = f"projects/{project}/global/images/{name}"
    root = f"https://compute.googleapis.com/compute/v1/projects/{project}/global/"
    candidate.match(candidate.HASH, checksum)
    system = name.startswith("ultra-runner-next-")
    body = dict(name=name, sourceType="RAW", rawDisk=dict(source=source), storageLocations=[region])
    if system:
        body["guestOsFeatures"] = [dict(type=feature) for feature in sorted(FEATURES)]
    claim = dict(request=str(uuid.uuid4()), target=target, source=source, checksum=checksum, body=body)
    _save(folder / (name + ".upload.json"), claim)

    claim["generation"] = candidate.match("[1-9][0-9]*", transfer())
    _save(folder / (name + ".insert.json"), claim)
    token = runner_clients.access_token()

    def get(path, **params):
        for attempt in range(3):
            try:
                return runner_clients.request(root + path, token, **params)
            except (OSError, HTTPException) as error:
                if (attempt == 2 or isinstance(error, HTTPError)
                        and error.code < 500 and error.code not in (408, 429)):
                    raise
                time.sleep(attempt + 1)

    try:
        op = runner_clients.request(root + "images", token, method="POST", requestId=claim["request"], body=body)
    except (OSError, HTTPException, ValueError):
        op = None
    identifier = _finish(get, claim, op, folder / (name + ".operation.json"))
    image = get("images/" + name)
    result = check_image(image, project, name, identifier, region, system)
    # RAW imports may omit rawDisk.source. In that case the frozen generation
    # and the exact submitted operation's numeric target ID are mandatory.
    if ((image.get("rawDisk") or {}).get("source") not in (None, "", source)
            or any(image.get(key) for key in ("sourceImage", "sourceDisk", "sourceSnapshot"))
            or _generation(execute, uri) != claim["generation"]):
        raise ValueError("image source does not match the submission")
    _save(folder / (name + ".verified.json"), dict(result, request=claim["request"]))
    return result
