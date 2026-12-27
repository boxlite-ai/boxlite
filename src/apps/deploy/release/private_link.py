"""Short-lived data connections via the bound ultra management host."""
from contextlib import contextmanager
from ipaddress import ip_address
import os
from select import select
import socket
import threading

from infra import isolation, rehearsal

SERVICES = {("envoy.ultra.internal", 6379), ("api.ultra.internal", 8443), ("otel.ultra.internal", 4318)}


@contextmanager
def cluster_port(service):
    """Connect from the VM through the authenticated Kubernetes API, never a public listener."""
    import json
    import re
    import subprocess
    if not isolation.managed():
        raise ValueError("management identity required")
    app, port = {"autoscaler-next": ("autoscaler", 8081), "envoy": ("envoy", 6379)}[service]
    args = ["kubectl", "--context", f"gke_{isolation.PROJECT}_us-east5_ultra", "--namespace", "ultra"]
    obj = json.loads(subprocess.check_output(
        [*args, "get", "service", service, "-o", "json"], stderr=subprocess.PIPE, timeout=15))
    meta, spec = obj["metadata"], obj["spec"]
    labels = {"app": app, "boxlite-stage": "ultra", "boxlite-pool": "next"}
    if app == "autoscaler":
        labels["boxlite-channel"] = "release"
    if (meta["name"] != service or meta["namespace"] != "ultra" or meta.get("deletionTimestamp")
            or not labels.items() <= meta["labels"].items() or spec["selector"] != labels
            or [(x["port"], x["targetPort"]) for x in spec["ports"]] != [(port, port)]):
        raise ValueError("wrong private service identity")
    # Let kubectl bind a free port. Wait for its own acknowledgement instead
    # of probing a fixed port which could belong to another local process.
    with subprocess.Popen([*args, "port-forward", "--address=127.0.0.1", "service/" + service, f":{port}"],
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as proc:
        try:
            if not select([proc.stdout], [], [], 20)[0]:
                raise TimeoutError("private service tunnel not ready")
            line = proc.stdout.readline(128).decode("ascii").strip()
            match = re.fullmatch(r"Forwarding from 127\.0\.0\.1:([0-9]+) -> " + str(port), line)
            if not match or not 1024 <= int(match[1]) <= 65535 or proc.poll() is not None:
                raise RuntimeError("unconfirmed private service tunnel")
            yield "127.0.0.1", int(match[1])
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def probe_image():
    from release import candidate
    return candidate.match("us-east5-docker[.]pkg[.]dev/" + isolation.PROJECT
                           + "/ultra-mock-[a-z0-9-]+/cache-probe@sha256:" + candidate.HASH,
                           os.environ["CP_CACHE_PROBE_IMAGE"])


def active():
    if not rehearsal.enabled.get():
        return False
    if not isolation.personal() or not isolation.private_proxy():
        raise ValueError("rehearsal requires the private management tunnel")
    return True


def receive(sock, length):
    data = bytearray()
    while len(data) < length:
        packet = sock.recv(length - len(data))
        if not packet:
            raise ConnectionError("truncated tunnel handshake")
        data.extend(packet)
    return bytes(data)


def connect(host, port, *, stack=None):
    if not active():
        return socket.create_connection((host, port), timeout=10)
    if stack is None:
        if (host, port) not in SERVICES:
            raise ValueError("unexpected private service")
        name = host.encode("ascii")
        address = bytes([3, len(name)]) + name
    else:
        ip = ip_address(host)
        fields = {"alloydb": ("database_ip", "database_port"), "valkey": ("valkey_host", "valkey_port")}
        if (stack["environment"] != "ultra" or stack["project"] != isolation.PROJECT
                or stack["region"] != "us-east5" or not ip.is_private or ip.is_loopback or ip.is_link_local
                or ip.version != 4 or ip.is_unspecified or port not in (5432, 6379)
                or tuple(stack[k] for k in fields[stack["module"]]) != (host, port)):
            raise ValueError("unverified stack endpoint")
        isolation.check_outputs(stack["module"], stack)
        address = bytes([1]) + ip.packed
    sock = socket.create_connection(("127.0.0.1", int(os.environ["CP_ULTRA_KUBE_PROXY_PORT"])), timeout=10)
    try:
        sock.sendall(bytes([5, 1, 0]))
        if receive(sock, 2) != bytes([5, 0]):
            raise ConnectionError("unexpected SOCKS authentication")
        sock.sendall(bytes([5, 1, 0]) + address + port.to_bytes(2, "big"))
        response = receive(sock, 4)
        if response[:3] != bytes([5, 0, 0]) or response[3] not in (1, 3, 4):
            raise ConnectionError("private tunnel rejected connection")
        size = receive(sock, 1)[0] if response[3] == 3 else {1: 4, 4: 16}[response[3]]
        receive(sock, size + 2)
        return sock
    except BaseException:
        sock.close()
        raise


@contextmanager
def forward(host, port, *, stack=None):
    """One local client, one fixed upstream. No global proxy or DNS changes."""
    if not active():
        yield host, port
        return
    with connect(host, port, stack=stack) as remote, socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(0.2)
        done = threading.Event()
        failures = []

        def copy():
            try:
                while not done.is_set():
                    try:
                        peer, _ = listener.accept()
                        break
                    except socket.timeout:
                        continue
                else:
                    return
                with peer:
                    peer.settimeout(10)
                    while not done.is_set():
                        for src in select([peer, remote], [], [], 0.2)[0]:
                            data = src.recv(65536)
                            if not data:
                                return
                            (peer if src is remote else remote).sendall(data)
            except OSError as error:
                failures.append(error)

        worker = threading.Thread(target=copy, daemon=True)
        worker.start()
        try:
            yield listener.getsockname()
        finally:
            done.set()
            worker.join(timeout=11)
        if failures or worker.is_alive():
            raise ConnectionError("private connection failed")


@contextmanager
def database(data, env):
    with forward(env["PGHOST"], int(env["PGPORT"]), stack=data) as (host, port):
        if host != env["PGHOST"]:
            # Retain PGHOST for TLS hostname verification.
            env = dict(env, PGHOSTADDR=host, PGPORT=str(port), PGGSSENCMODE="disable")
        yield env


def api(url, path, token, body):
    import json
    import ssl
    from http.client import HTTPSConnection

    if not (active() or isolation.managed()) or not token or (url.hostname, url.port) != ("api.ultra.internal", 8443):
        raise ValueError("invalid private API")
    tls = ssl.create_default_context(cafile=os.environ["CP_API_CA_FILE"])
    conn = HTTPSConnection(url.hostname, url.port, timeout=20, context=tls)
    try:
        with connect(url.hostname, url.port) as raw:
            conn.sock = tls.wrap_socket(raw, server_hostname=url.hostname)
            conn.request("POST", path, body=json.dumps(body),
                         headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
            response = conn.getresponse()
            data = response.read(32 * 1024**2 + 1)
            if response.status != 200 or len(data) > 32 * 1024**2:
                raise RuntimeError("private API response unverified")
            return json.loads(data)
    finally:
        conn.close()
