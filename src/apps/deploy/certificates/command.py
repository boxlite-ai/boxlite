"""C1 installation creates immutable, pinned Secrets only in the attached ultra generation."""
import base64
import http.client
import ipaddress
import json
import socket
import ssl

from certificates.material import API, ENDPOINT, FILES, ISSUER, inspect, require, sha
from infra import isolation, run
from jobs import components
from release import lifecycle, state


def desired(directory):
    for name, files in FILES.items():
        yield name, {file: (directory / name / file).read_bytes() for file in files}
    # Existing authenticated calls from the scaler to the API use this public trust file.
    yield "ultra-api-ca", {"ca.crt": (directory / "trust/https-ca.crt").read_bytes()}


def install(cluster, directory, pin, fence, check_only=False):
    labels = {"boxlite-pool": "next", "boxlite-stage": "ultra", "boxlite-channel": "release"}
    missing = []
    for name, files in desired(directory):
        data = {key: base64.b64encode(value).decode("ascii") for key, value in files.items()}
        meta = dict(namespace="ultra", name=name, labels=labels, annotations={"boxlite.io/trust-pin": pin})
        obj = dict(apiVersion="v1", kind="Secret", type="Opaque", immutable=True, metadata=meta, data=data)
        # Compare every existing object before creating any. An interrupted create can
        # only resume with the exact same bytes. Never update/delete an existing key.
        existing = cluster.get("secret", name)
        if existing is None:
            missing.append(obj)
            continue
        require(existing.get("immutable") is True and existing.get("type") == "Opaque"
                and existing.get("data") == data and not existing["metadata"].get("deletionTimestamp")
                and existing["metadata"]["name"] == name
                and existing["metadata"]["labels"].get("boxlite-channel") == "release"
                and existing["metadata"].get("annotations", {}).get("boxlite.io/trust-pin") == pin,
                "existing certificate material differs")
    if check_only:
        require(not missing, "certificate material missing")
        return
    for obj in missing:
        fence()
        cluster.kube("create", "-f", "-", data=json.dumps(obj))
    install(cluster, directory, pin, fence, check_only=True)


def verify_live(trust, verified, cidr):
    # Check the actual server identities, including the presented leaf, through private DNS.
    subnet = ipaddress.IPv4Network(cidr)
    require(subnet.is_private, "private generation network required")
    ctx = ssl.create_default_context(cafile=str(trust / "https-ca.crt"))
    for host, name in ((API, "ultra-api-tls"), (ISSUER, "ultra-autoscaler-tls")):
        records = socket.getaddrinfo(host, 8443, socket.AF_INET, socket.SOCK_STREAM)
        ips = {row[4][0] for row in records}
        require(len(ips) == 1 and ipaddress.IPv4Address(next(iter(ips))) in subnet,
                "expected one private service address in this generation")
        with socket.create_connection((ips.pop(), 8443), timeout=10) as sock, \
                ctx.wrap_socket(sock, server_hostname=host) as stream:
            expected = verified["certificates"][name + "/tls.crt"]["sha256"]
            require(sha(stream.getpeercert(binary_form=True)) == expected, "unexpected HTTPS identity")
            if host == ISSUER:
                stream.sendall(b"GET /ready HTTP/1.1\r\nHost: autoscaler.ultra.internal\r\nConnection: close\r\n\r\n")
                with http.client.HTTPResponse(stream) as response:
                    response.begin()
                    require(response.status == 200, "issuer unavailable")


def deploy(ctx, verb, directory, pin):
    require(isolation.managed(), "managed ultra required")
    with state.locked(ctx.directory) as fence:
        lifecycle.authorize(ctx, "autoscaler")
        record = lifecycle.current(ctx)
        require(record["phase"] == "ready" and "rehearsal" not in record
                and not (ctx.directory / "active.json").exists(), "native generation not ready or busy")
        gke = components.scope("ultra", {"gke": run.read("ultra", "gke")})
        require(gke["region"] == ctx.region and gke.get("runner_issuer") == ENDPOINT,
                "private issuer not enabled")
        verified = inspect(directory, pin)
        cluster = components.Cluster(gke)
        generation = ctx.directory / record["id"]
        marker = generation / "cert-init.json"
        if verb == "install":
            fence()
            if not marker.exists():
                state.publish(marker, verified)
            require(state.read(marker) == verified, "certificate installation changed")
        install(cluster, directory, pin, fence, check_only=verb != "install")
        if verb == "verify":
            verify_live(directory / "trust", verified, record["outputs"]["cidr"])
        return dict(verified, scope="managed-ultra", live_https=verb == "verify")
