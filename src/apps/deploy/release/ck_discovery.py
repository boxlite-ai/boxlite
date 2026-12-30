"""Resolve one Ready ultra ClickHouse Pod. Never resend an issued SQL query."""
import base64
import http.client
import ipaddress
import json
import re
import socket
import ssl
import subprocess
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

POD = "/api/v1/namespaces/ultra/pods/clickhouse-0"


def private_ip(value):
    ip = ipaddress.IPv4Address(value)
    if not isinstance(value, str) or not any(ip in ipaddress.ip_network(block) for block in (
            "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")):
        raise ValueError("private endpoint required")
    return str(ip)


def cluster_info(doc):
    if doc["name"] != "ultra" or doc["location"] != "us-east5":
        raise ValueError("unexpected GKE cluster")
    return dict(ip=private_ip(doc["privateClusterConfig"]["privateEndpoint"]), ca=base64.b64decode(
        doc["masterAuth"]["clusterCaCertificate"], validate=True).decode("ascii"))


def address(doc):
    meta, status = doc["metadata"], doc["status"]
    owners = [r for r in meta["ownerReferences"] if r.get("controller")]
    ready = [r["status"] for r in status["conditions"] if r["type"] == "Ready"]
    if (doc["kind"] != "Pod" or meta["namespace"] != "ultra" or meta["name"] != "clickhouse-0"
            or meta["labels"]["app"] != "clickhouse" or meta.get("deletionTimestamp")
            or len(owners) != 1 or owners[0]["kind"] != "StatefulSet" or owners[0]["name"] != "clickhouse"
            or status["phase"] != "Running" or ready != ["True"]
            or status["podIPs"] != [{"ip": status["podIP"]}]):
        raise ValueError("expected a single Ready ultra ClickHouse Pod")
    return private_ip(status["podIP"])


def lookup(stream, cluster, token):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.load_verify_locations(cadata=cluster["ca"])
    host = private_ip(cluster["ip"])
    stream.settimeout(15)
    with ctx.wrap_socket(stream, server_hostname=host) as tls:
        # Never reconnect to an unverified address if the transport closes.
        auth = token()
        if not auth or not auth.isprintable():
            raise ValueError("missing GKE authorization")
        request = f"GET {POD} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {auth}\r\nConnection: close\r\n\r\n"
        tls.sendall(request.encode("ascii"))
        with http.client.HTTPResponse(tls) as response:
            response.begin()
            if response.status != 200:
                raise ValueError("cannot read ultra ClickHouse Pod")
            return address(json.loads(response.read(524288)))


def discover(profile, ssh):
    """Use the operator's existing cluster read access. No kubeconfig or remote credentials."""
    from cpctrl import workstation
    from release import operator_profile
    account = workstation.account(project=profile.project)
    doc = json.loads(operator_profile.output(
        "gcloud", "container", "clusters", "describe", "ultra", "--region=us-east5",
        "--account", account, "--project", profile.project, "--format=json(name,location,"
        "privateClusterConfig.privateEndpoint,masterAuth.clusterCaCertificate)"))
    cluster = cluster_info(doc)
    endpoint = cluster["ip"]
    with socket.socketpair() as (local, remote):
        with subprocess.Popen([*ssh[:-1], "-W", endpoint + ":443", ssh[-1]],
                              stdin=remote, stdout=remote, stderr=subprocess.DEVNULL) as child:
            remote.close()
            try:
                return lookup(local, cluster, lambda: operator_profile.output(
                    "gcloud", "auth", "print-access-token", "--account", account, "--quiet"))
            finally:
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(3)
                    except subprocess.TimeoutExpired:
                        child.kill()


def managed(project):
    """Optional direct lookup. No caller-supplied cluster, CA or redirect receives the VM token."""
    if not re.fullmatch("[a-z][a-z0-9-]{4,28}[a-z0-9]", project):
        raise ValueError("unexpected GKE project")

    class NoRedirect(HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None

    client = build_opener(ProxyHandler({}), NoRedirect())
    url = "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token"
    request = Request(url, headers={"Metadata-Flavor": "Google"})
    with client.open(request, timeout=5) as response:
        if response.status != 200 or response.headers.get("Metadata-Flavor") != "Google":
            raise ValueError("unexpected metadata response")
        token = json.loads(response.read(16384))["access_token"]
    path = f"https://container.googleapis.com/v1/projects/{project}/locations/us-east5/clusters/ultra"
    with client.open(Request(path, headers={"Authorization": "Bearer " + token}), timeout=10) as response:
        if response.status != 200:
            raise ValueError("cannot verify ultra cluster")
        cluster = cluster_info(json.loads(response.read(1048576)))
    with socket.create_connection((cluster["ip"], 443), timeout=5) as stream:
        return lookup(stream, cluster, lambda: token)
