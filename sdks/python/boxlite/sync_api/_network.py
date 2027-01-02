"""SyncNetworkHandle - synchronous network operations for a box."""

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from boxlite import (
        InboundNetworkSpec,
        OutboundNetworkSpec,
        TunnelOptions,
    )

    from ._box import SyncBox

__all__ = ["SyncBoxTunnel", "SyncNetworkHandle", "SyncTunnelForwarder"]


class SyncTunnelForwarder:
    def __init__(self, box: "SyncBox", forwarder) -> None:
        self._box = box
        self._forwarder = forwarder

    def local_addr(self):
        return self._forwarder.local_addr()

    def wait(self) -> None:
        self._box._sync(self._forwarder.wait())

    def close(self) -> None:
        self._box._sync(self._forwarder.close())


class SyncBoxTunnel:
    """Prepared one-shot synchronous tunnel handle."""

    def __init__(self, box: "SyncBox", tunnel) -> None:
        self._box = box
        self._tunnel = tunnel

    def connect(self):
        """Consume the tunnel and return its bidirectional byte stream."""
        return self._box._sync(self._tunnel.connect())

    def uri(self):
        """Return the public URL of a remote tunnel, or ``None`` for a local one."""
        return self._tunnel.uri()

    def is_public(self) -> bool:
        return self._tunnel.is_public()

    def token(self) -> str | None:
        return self._tunnel.token()

    def forward(self, listen) -> SyncTunnelForwarder:
        return SyncTunnelForwarder(
            self._box, self._box._sync(self._tunnel.forward(listen))
        )


class SyncNetworkHandle:
    """Synchronous wrapper for a box's network handle."""

    def __init__(self, box: "SyncBox") -> None:
        self._owner = box

    def managed_proxy_status(self):
        """Read the saved proxy name from the Cloud Box details."""
        info = self._owner._sync(self._owner._box.info(verify_proxy=True))
        if info.network is None or not info.network.outbound.proxy_known:
            raise RuntimeError("Proxy binding unavailable")
        binding = info.network.outbound
        result = {"proxy": binding.proxy}
        if binding.udp is not None:
            result["udp"] = binding.udp
        return result

    def update_inbound(self, spec: "InboundNetworkSpec") -> None:
        """Replace the inbound policy; non-empty allowlists are unsupported."""
        self._owner._sync(self._owner._box.network.update_inbound(spec))

    def update_outbound(
        self,
        spec: "OutboundNetworkSpec | None" = None,
        *,
        udp: str | None = None,
        **kwargs,
    ):
        """Replace rules, or pass only proxy to bind a name or unbind with None."""
        network = self._owner._box.network
        if udp is not None:
            kwargs["udp"] = udp
        return self._owner._sync(network.update_outbound(spec, **kwargs))

    def tunnel(
        self,
        target: "tuple[str, int] | tuple[str, int, int, int]",
        options: "TunnelOptions | None" = None,
    ) -> SyncBoxTunnel:
        """Prepare a one-shot tunnel to a TCP service inside the box.

        ``target`` is the service's address as seen from the box; its host must
        be localhost or the guest IP for now. ``options`` defaults to public.
        """
        tunnel = self._owner._create_tunnel(target, options)
        return SyncBoxTunnel(self._owner, tunnel)

    def revoke_tunnel(self, port: int) -> None:
        """Revoke the tunnel for a port; open connections are not closed."""
        if not isinstance(port, int) or not 1 <= port <= 65535:
            raise ValueError("port must be an integer between 1 and 65535")
        self._owner._revoke_tunnel(port)
