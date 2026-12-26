"""Synchronous access to organization secrets."""

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ..boxlite import Secret, SecretHandle, SecretIdentity, SecretMetadata
    from ._boxlite import SyncBoxlite

__all__ = ["SyncSecretHandle"]


class SyncSecretHandle:
    def __init__(self, runtime: "SyncBoxlite", handle: "SecretHandle") -> None:
        self._runtime = runtime
        self._handle = handle

    def create(self, secret: "Secret") -> "SecretIdentity":
        self._runtime._require_started()
        return self._runtime._sync(self._handle.create(secret))

    def list(self) -> list["SecretMetadata"]:
        self._runtime._require_started()
        return self._runtime._sync(self._handle.list())

    def remove(self, id: str) -> tuple[()]:
        self._runtime._require_started()
        return self._runtime._sync(self._handle.remove(id))
