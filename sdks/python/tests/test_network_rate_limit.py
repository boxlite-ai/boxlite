"""Network bandwidth caps on AdvancedBoxOptions and the BoxInfo readback."""

import importlib.util

import pytest

NATIVE_MODULE_ABSENT = importlib.util.find_spec("boxlite.boxlite") is None

if not NATIVE_MODULE_ABSENT:
    from boxlite import (
        AdvancedBoxOptions,
        BoxOptions,
        InvalidArgumentError,
        NetworkRateLimit,
    )

pytestmark = pytest.mark.skipif(
    NATIVE_MODULE_ABSENT, reason="native extension module not built"
)

# The bridge caps bucket size at (1<<62)/1000 bytes; this is one step past the
# largest kilobit rate that fits.
ABOVE_BRIDGE_CEILING = 368_934_881_474_192


def test_rate_limit_defaults_to_unset():
    options = BoxOptions(image="alpine:latest", advanced=AdvancedBoxOptions())
    assert options.advanced.network_rate_limit is None


def test_rate_limit_keeps_positive_caps():
    options = BoxOptions(
        image="alpine:latest",
        advanced=AdvancedBoxOptions(
            network_rate_limit=NetworkRateLimit(tx_kbps=20_000, rx_kbps=200_000)
        ),
    )
    limit = options.advanced.network_rate_limit
    assert (limit.tx_kbps, limit.rx_kbps) == (20_000, 200_000)


def test_rate_limit_accepts_zero_as_unset():
    limit = NetworkRateLimit(tx_kbps=0, rx_kbps=None)
    assert (limit.tx_kbps, limit.rx_kbps) == (0, None)


@pytest.mark.parametrize("field", ["tx_kbps", "rx_kbps"])
def test_rate_limit_rejects_caps_above_the_bridge_ceiling(field):
    with pytest.raises(InvalidArgumentError):
        NetworkRateLimit(**{field: ABOVE_BRIDGE_CEILING})


@pytest.mark.parametrize("field", ["tx_kbps", "rx_kbps"])
def test_rate_limit_rejects_negative_and_non_integer_values(field):
    for value in (-1, 1.5, "1000"):
        with pytest.raises((OverflowError, TypeError)):
            NetworkRateLimit(**{field: value})


def test_rate_limit_exposes_only_the_public_fields():
    for field in (
        "tx_burst_bytes",
        "rx_burst_bytes",
        "tx_pps",
        "rx_pps",
        "max_active_connections",
        "max_new_cps",
        "cps_burst",
        "txBurstBytes",
        "rxBurstBytes",
        "txPps",
        "rxPps",
        "maxActiveConnections",
        "maxNewCps",
        "cpsBurst",
    ):
        with pytest.raises(TypeError):
            NetworkRateLimit(tx_kbps=1000, **{field: 0})
        with pytest.raises(AttributeError):
            setattr(NetworkRateLimit(), field, 0)
