"""Boundary tests for managed-volume `sub_path` in Python options.

The tests construct the native ``BoxOptions`` pyclass directly, so they need
the built extension (`make dev:python`) and run with the integration suite.
"""

import pytest

import boxlite

pytestmark = pytest.mark.integration


def test_py_managed_subpath_promotes_to_typed_mount():
    """A managed dict accepts the typed mount selector across PyO3 extraction."""
    options = boxlite.BoxOptions(
        volumes=[
            {
                "managed_volume": "workspace",
                "guest_path": "/workspace",
                "read_only": True,
                "sub_path": "team/backend",
            }
        ]
    )
    assert isinstance(options, boxlite.BoxOptions)


def test_py_subpath_requires_a_managed_volume():
    """A host bind has no server-side selector for `sub_path` to name."""
    with pytest.raises(RuntimeError, match="sub_path requires managed_volume"):
        boxlite.BoxOptions(
            volumes=[
                {
                    "host_path": "/tmp/data",
                    "guest_path": "/data",
                    "sub_path": "team/backend",
                }
            ]
        )
