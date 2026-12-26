"""Loopback wire checks for the personal ultra management link."""
from concurrent.futures import ThreadPoolExecutor
import os
import socket
from unittest import TestCase
from unittest.mock import patch

from infra import rehearsal
from release import private_link as link
from test_ultra import stacks


class PrivateLink(TestCase):
    def setUp(self):
        self.proxy = self.enterContext(socket.socket())
        self.proxy.bind(("127.0.0.1", 0))
        self.proxy.listen(1)
        self.proxy.settimeout(3)
        self.enterContext(patch.dict(os.environ, CP_ULTRA_KUBE_PROXY_PORT=str(self.proxy.getsockname()[1])))
        self.enterContext(patch.object(link.isolation, "personal", return_value=True))
        self.enterContext(patch.object(link.isolation, "require_project"))
        self.pool = self.enterContext(ThreadPoolExecutor(max_workers=1))
        token = rehearsal.enabled.set(True)
        self.addCleanup(rehearsal.enabled.reset, token)

    def server(self, target, reply=True):
        peer, _ = self.proxy.accept()
        with peer:
            peer.settimeout(3)
            self.assertEqual(link.receive(peer, 3), bytes([5, 1, 0]))
            peer.sendall(bytes([5, 0]))
            self.assertEqual(link.receive(peer, 3), bytes([5, 1, 0]))
            self.assertEqual(link.receive(peer, len(target)), target)
            peer.sendall(bytes([5, 0 if reply else 1, 0, 1, 0, 0, 0, 0, 0, 0]))
            if reply:
                self.assertEqual(link.receive(peer, 4), b"ping")
                peer.sendall(b"pong")

    def test_domain_resolved_on_management_host_and_rejection_is_final(self):
        host = "envoy.ultra.internal"
        target = bytes([3, len(host)]) + host.encode() + (6379).to_bytes(2, "big")
        server = self.pool.submit(self.server, target)
        with link.forward(host, 6379) as local, socket.create_connection(local, timeout=3) as client:
            client.sendall(b"ping")
            self.assertEqual(link.receive(client, 4), b"pong")
        server.result()
        server = self.pool.submit(self.server, target, False)
        with self.assertRaises(ConnectionError):
            link.connect(host, 6379)
        server.result()

    def test_database_uses_only_stack_address_and_preserves_tls_host(self):
        db = dict(stacks()["alloydb"], cluster="projects/example-ultra/locations/us-east5/clusters/ultra")
        source = dict(PGHOST=db["database_ip"], PGPORT="5432", PGSSLMODE="verify-full")
        target = bytes([1]) + socket.inet_aton(source["PGHOST"]) + (5432).to_bytes(2, "big")
        server = self.pool.submit(self.server, target)
        with link.database(db, source) as actual:
            self.assertEqual(actual["PGHOST"], source["PGHOST"])
            self.assertEqual(actual["PGSSLMODE"], "verify-full")
            self.assertEqual(actual["PGHOSTADDR"], "127.0.0.1")
            with socket.create_connection((actual["PGHOSTADDR"], int(actual["PGPORT"])), timeout=3) as client:
                client.sendall(b"ping")
                self.assertEqual(link.receive(client, 4), b"pong")
        server.result()
        with self.assertRaises(ValueError):
            link.connect("127.0.0.1", 5432, stack=db)

    def test_no_direct_fallback_or_general_proxy(self):
        with patch.object(socket, "create_connection") as call:
            for host, port in [("api.stage.internal", 8443), ("api.ultra.internal", 22),
                               ("metadata.google.internal", 80), ("127.0.0.1", 5432)]:
                with self.assertRaises(ValueError):
                    link.connect(host, port)
            with patch.dict(os.environ, {}, clear=True), self.assertRaises(ValueError):
                link.connect("api.ultra.internal", 8443)
            call.assert_not_called()
