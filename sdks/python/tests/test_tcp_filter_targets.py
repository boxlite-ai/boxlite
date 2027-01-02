from __future__ import annotations

import socket

import pytest

from tests import tcp_filter_targets


def _fake_getaddrinfo(mapping):
    def getaddrinfo(hostname, port, family=0, type=0, proto=0, flags=0):
        del port, family, type, proto, flags
        return [
            (
                socket.AF_INET,
                socket.SOCK_STREAM,
                6,
                "",
                (ip, tcp_filter_targets.DEFAULT_TCP_PORT),
            )
            for ip in mapping.get(hostname, [])
        ]

    return getaddrinfo


def _configure(monkeypatch, mapping, reachable=None):
    monkeypatch.setattr(
        tcp_filter_targets.socket, "getaddrinfo", _fake_getaddrinfo(mapping)
    )

    class Connection:
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

    def create_connection(address, timeout=0):
        del timeout
        if reachable is not None and address[0] not in reachable:
            raise OSError(f"unreachable: {address[0]}")
        return Connection()

    monkeypatch.setattr(
        tcp_filter_targets.socket, "create_connection", create_connection
    )


def test_resolve_live_targets_picks_blocked_host_outside_allowed_subnet(monkeypatch):
    _configure(
        monkeypatch,
        {
            "example.com": ["203.0.113.10"],
            "example.org": ["203.0.113.11"],
            "github.com": ["198.51.100.7"],
        },
    )

    targets = tcp_filter_targets.resolve_live_targets()

    assert targets.allowed_ip == "203.0.113.10"
    assert targets.allowed_cidr == "203.0.113.0/24"
    assert targets.blocked_ip == "198.51.100.7"


def test_resolve_live_targets_reports_missing_external_subnet(monkeypatch):
    _configure(
        monkeypatch,
        {
            "example.com": ["198.18.2.10"],
            "example.org": ["198.18.2.20"],
            "github.com": ["198.18.2.30"],
        },
    )

    with pytest.raises(
        tcp_filter_targets.LiveTargetsUnavailable,
        match="outside 198.18.2.0/24",
    ):
        tcp_filter_targets.resolve_live_targets()


def test_pick_reachable_ipv4_skips_unreachable_candidates(monkeypatch):
    _configure(
        monkeypatch,
        {"example.com": ["203.0.113.10", "203.0.113.20"]},
        reachable={"203.0.113.20"},
    )

    assert tcp_filter_targets._pick_reachable_ipv4("example.com") == "203.0.113.20"


def test_disabled_network_cases_do_not_require_live_targets(monkeypatch):
    import boxlite

    monkeypatch.setattr(boxlite, "NetworkSpec", object, raising=False)
    from tests import test_tcp_filter

    assert issubclass(
        test_tcp_filter.TestDisabledNetwork, test_tcp_filter.TCPFilterTestBase
    )
    assert not issubclass(
        test_tcp_filter.TestDisabledNetwork,
        test_tcp_filter.LiveNetworkTestBase,
    )
    assert issubclass(
        test_tcp_filter.TestDefaultFullAccess,
        test_tcp_filter.LiveNetworkTestBase,
    )


def test_live_targets_fixture_skips_missing_prerequisite(monkeypatch):
    import boxlite

    monkeypatch.setattr(boxlite, "NetworkSpec", object, raising=False)
    from tests import test_tcp_filter

    def unavailable():
        raise tcp_filter_targets.LiveTargetsUnavailable("single subnet")

    monkeypatch.setattr(test_tcp_filter, "resolve_live_targets", unavailable)
    with pytest.raises(
        pytest.skip.Exception,
        match="Live network prerequisite unavailable: single subnet",
    ):
        test_tcp_filter.live_targets.__wrapped__()
