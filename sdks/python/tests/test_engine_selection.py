"""Engine selection options on AdvancedBoxOptions and SimpleBox."""

import importlib.util

import pytest

NATIVE_MODULE_ABSENT = importlib.util.find_spec("boxlite.boxlite") is None

if not NATIVE_MODULE_ABSENT:
    from boxlite import (
        AdvancedBoxOptions,
        BoxOptions,
        InvalidArgumentError,
        SimpleBox,
    )

pytestmark = pytest.mark.skipif(
    NATIVE_MODULE_ABSENT, reason="native extension module not built"
)


def test_engine_defaults_to_none():
    assert AdvancedBoxOptions().engine is None


@pytest.mark.parametrize("engine", ["libkrun", "native"])
def test_engine_accepts_selectable_values(engine):
    options = BoxOptions(
        image="alpine:latest",
        advanced=AdvancedBoxOptions(engine=engine),
    )
    assert options.advanced.engine == engine


def test_engine_setter_validates_and_resets_to_none():
    advanced = AdvancedBoxOptions(engine="libkrun")
    assert advanced.engine == "libkrun"

    advanced.engine = "native"
    assert advanced.engine == "native"

    advanced.engine = None
    assert advanced.engine is None


@pytest.mark.parametrize("invalid", ["", "firecracker", "NATIVE", "Libkrun", "bogus"])
def test_engine_rejects_invalid_values(invalid):
    with pytest.raises(InvalidArgumentError):
        AdvancedBoxOptions(engine=invalid)

    advanced = AdvancedBoxOptions(engine="libkrun")
    with pytest.raises(InvalidArgumentError):
        advanced.engine = invalid
    assert advanced.engine == "libkrun"


def test_simplebox_forwards_advanced_engine():
    box = SimpleBox(
        image="alpine:latest",
        advanced=AdvancedBoxOptions(engine="native"),
    )
    assert box._box_options.advanced.engine == "native"
