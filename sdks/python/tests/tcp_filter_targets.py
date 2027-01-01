from __future__ import annotations

import ipaddress
import socket
from dataclasses import dataclass

ALLOWED_HOST = "example.com"
SECONDARY_ALLOWED_HOST = "example.org"
BLOCKED_HOST = "github.com"
BLOCKED_IP_CANDIDATES = ("example.org", "github.com")
DEFAULT_TCP_PORT = 80


class LiveTargetsUnavailable(RuntimeError):
    pass


@dataclass(frozen=True)
class LiveTargets:
    allowed_host: str
    second_allowed_host: str
    blocked_host: str
    allowed_ip: str
    blocked_ip: str
    allowed_cidr: str


def _iter_ipv4_addresses(hostname: str) -> list[str]:
    seen: set[str] = set()
    addresses: list[str] = []
    for family, socktype, proto, _canonname, sockaddr in socket.getaddrinfo(
        hostname,
        DEFAULT_TCP_PORT,
        family=socket.AF_INET,
        type=socket.SOCK_STREAM,
    ):
        del family, socktype, proto
        ip = sockaddr[0]
        if ip not in seen:
            seen.add(ip)
            addresses.append(ip)
    return addresses


def _pick_reachable_ipv4(
    hostname: str,
    *,
    excluded_network: ipaddress.IPv4Network | None = None,
) -> str:
    candidates = _iter_ipv4_addresses(hostname)
    if not candidates:
        raise LiveTargetsUnavailable(f"No IPv4 addresses resolved for {hostname}")

    errors: list[str] = []
    for ip in candidates:
        if excluded_network and ipaddress.ip_address(ip) in excluded_network:
            continue
        try:
            with socket.create_connection((ip, DEFAULT_TCP_PORT), timeout=5):
                return ip
        except OSError as exc:
            errors.append(f"{ip}: {exc}")

    if excluded_network:
        raise LiveTargetsUnavailable(
            f"No reachable IPv4 addresses for {hostname} outside {excluded_network}. "
            f"Tried: {', '.join(errors) or 'no eligible addresses'}"
        )

    raise LiveTargetsUnavailable(
        f"No reachable IPv4 addresses for {hostname}. Tried: {', '.join(errors)}"
    )


def resolve_live_targets() -> LiveTargets:
    allowed_ip = _pick_reachable_ipv4(ALLOWED_HOST)
    allowed_network = ipaddress.ip_network(f"{allowed_ip}/24", strict=False)

    if not _iter_ipv4_addresses(SECONDARY_ALLOWED_HOST):
        raise LiveTargetsUnavailable(
            f"No IPv4 addresses resolved for {SECONDARY_ALLOWED_HOST}"
        )

    _pick_reachable_ipv4(BLOCKED_HOST)

    blocked_ip = None
    for candidate in BLOCKED_IP_CANDIDATES:
        try:
            candidate_ip = _pick_reachable_ipv4(
                candidate,
                excluded_network=allowed_network,
            )
        except LiveTargetsUnavailable:
            continue
        blocked_ip = candidate_ip
        break

    if blocked_ip is None:
        raise LiveTargetsUnavailable(
            f"Failed to find a reachable blocked host outside {allowed_network} "
            f"from candidates {BLOCKED_IP_CANDIDATES!r}"
        )

    return LiveTargets(
        allowed_host=ALLOWED_HOST,
        second_allowed_host=SECONDARY_ALLOWED_HOST,
        blocked_host=BLOCKED_HOST,
        allowed_ip=allowed_ip,
        blocked_ip=blocked_ip,
        allowed_cidr=str(allowed_network),
    )
