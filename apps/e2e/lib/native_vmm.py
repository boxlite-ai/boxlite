"""Native VMM prerequisite gate shared by resize and runtime-mount E2E cases."""

from __future__ import annotations

import os
import re
from contextlib import contextmanager

import pytest
from boxlite.errors import UnsupportedError

REQUIRE_NATIVE_VMM_ENV = "BOXLITE_E2E_REQUIRE_NATIVE_VMM"

# Exact core/Runner rejection strings emitted when a box runs a non-native VMM
# (e.g. Libkrun) on an operation that requires Native Linux x86_64:
# - src/boxlite/src/litebox/resize.rs
# - src/boxlite/src/litebox/box_impl/mounts.rs
_NON_NATIVE_VMM_SUBSTRINGS = (
    "CPU resize requires Native Linux x86_64",
    "resize requires the native Linux VMM",
)
_RUNTIME_MOUNT_NON_NATIVE_RE = re.compile(
    r"runtime directory mounts need the native VMM; box \S+ runs (?!Native\b)\w+"
)


def is_non_native_vmm_rejection(error: BaseException) -> bool:
    """Return True only for an UnsupportedError from a non-native VMM rejection."""
    if not isinstance(error, UnsupportedError):
        return False
    message = str(error)
    return any(marker in message for marker in _NON_NATIVE_VMM_SUBSTRINGS) or bool(
        _RUNTIME_MOUNT_NON_NATIVE_RE.search(message)
    )


@contextmanager
def skip_unless_native_vmm(*, remote: bool):
    """Skip on remote stages when a box runs a non-native VMM, unless required.

    Local stacks (`remote=False`) and runs with `BOXLITE_E2E_REQUIRE_NATIVE_VMM=1`
    never skip, so Native VMM regressions fail loudly. Any other error — including
    generic `"server does not support box resize"`, 404/500, or unrelated
    `UnsupportedError` — always re-raises.
    """
    try:
        yield
    except UnsupportedError as exc:
        required = os.getenv(REQUIRE_NATIVE_VMM_ENV) == "1"
        if remote and not required and is_non_native_vmm_rejection(exc):
            pytest.skip(
                f"requires Native VMM (set {REQUIRE_NATIVE_VMM_ENV}=1 to require): {exc}"
            )
        raise
