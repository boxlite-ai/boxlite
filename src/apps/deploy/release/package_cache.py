"""Reuse the unchanged Runner archive across one component publication."""
import hashlib
import os
from pathlib import Path
import stat
import tempfile

from release import candidate, image_import, images


def _verify(path, runner):
    if (candidate.digest(path) != runner["package_sha256"]
            or images.archive_digest(path) != runner["binary_digest"]):
        raise ValueError("Runner package or binary digest mismatch")


def verify(runner, cache=None):
    uri = runner["package_uri"]
    if cache is None:
        # An independent verification must always read the actual cloud bytes.
        with tempfile.TemporaryDirectory() as work:
            archive = Path(work) / "runner-next.tar.gz"
            images.execute("gcloud", "storage", "cp", uri, archive)
            _verify(archive, runner)
        return

    # Never use the local filesystem as proof of cloud identity or availability.
    # Both the URI and immutable GCS generation must still match on every hit.
    generation = image_import._generation(images.execute, uri)
    checksum = candidate.match(candidate.HASH, runner["package_sha256"])
    key = hashlib.sha256(f"{uri}#{generation}:{checksum}".encode()).hexdigest()
    cached = cache / key
    if cached.exists() or cached.is_symlink():
        info = cached.lstat()
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or info.st_nlink != 1 or info.st_mode & 0o077):
            raise ValueError("unsafe Runner package cache")
        if candidate.digest(cached) == checksum:
            if images.archive_digest(cached) != runner["binary_digest"]:
                raise ValueError("Runner binary digest mismatch")
            return

    with tempfile.TemporaryDirectory(dir=cache) as work:
        archive = Path(work) / "runner-next.tar.gz"
        images.execute("gcloud", "storage", "cp", f"{uri}#{generation}", archive)
        _verify(archive, runner)
        if image_import._generation(images.execute, uri) != generation:
            raise ValueError("Runner package changed during verification")
        archive.chmod(0o600)
        archive.replace(cached)
