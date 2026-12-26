"""VMM selection options on AdvancedBoxOptions and SimpleBox."""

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


def test_vmm_defaults_to_none():
    assert AdvancedBoxOptions().vmm is None


@pytest.mark.parametrize("vmm", ["libkrun", "native"])
def test_vmm_accepts_selectable_values(vmm):
    options = BoxOptions(
        image="alpine:latest",
        advanced=AdvancedBoxOptions(vmm=vmm),
    )
    assert options.advanced.vmm == vmm


def test_vmm_setter_validates_and_resets_to_none():
    advanced = AdvancedBoxOptions(vmm="libkrun")
    assert advanced.vmm == "libkrun"

    advanced.vmm = "native"
    assert advanced.vmm == "native"

    advanced.vmm = None
    assert advanced.vmm is None


@pytest.mark.parametrize("invalid", ["", "firecracker", "NATIVE", "Libkrun", "bogus"])
def test_vmm_rejects_invalid_values(invalid):
    with pytest.raises(InvalidArgumentError):
        AdvancedBoxOptions(vmm=invalid)

    advanced = AdvancedBoxOptions(vmm="libkrun")
    with pytest.raises(InvalidArgumentError):
        advanced.vmm = invalid
    assert advanced.vmm == "libkrun"


def test_simplebox_forwards_advanced_vmm():
    box = SimpleBox(
        image="alpine:latest",
        runtime=object(),
        advanced=AdvancedBoxOptions(vmm="native"),
    )
    assert box._box_options.advanced.vmm == "native"
