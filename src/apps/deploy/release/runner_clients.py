"""Private release API, GCP REST and cp-scaler adapters. No implicit write retries."""
import json
import os
import subprocess
import time
from urllib.error import HTTPError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

from release.discovery import discover, registrations, require
from release.osconfig import OSConfig


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def request(url, token, *, method="GET", body=None, missing=False, **params):
    require(token, "Empty bearer token")
    if params:
        url += "?" + urlencode(params)
    req = Request(url, method=method,
                  data=json.dumps(body).encode() if body is not None else None,
                  headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
    try:
        with build_opener(NoRedirect(), ProxyHandler({})).open(req, timeout=20) as response:
            data = response.read(32 * 1024**2 + 1)
            require(len(data) <= 32 * 1024**2, "Oversized release response")
            return json.loads(data)
    except HTTPError as error:
        if missing and error.code == 404:
            error.close()
            return None
        raise


def access_token():
    token = subprocess.check_output(
        ["gcloud", "auth", "print-access-token"], timeout=20, text=True, stderr=subprocess.PIPE).strip()
    require(token and not any(c.isspace() for c in token), "Invalid bearer token")
    return token


class Clients:
    def __init__(self, env, project, region, release_id):
        if env == "ultra":
            from infra import isolation
            from release.candidate import ULTRA_PROJECT
            require(ULTRA_PROJECT and project == ULTRA_PROJECT and os.environ.get("CP_ENVIRONMENT") == env
                    and ((isolation.personal() and region == os.getenv("CP_REGION"))
                         or os.environ.get("CP_RELEASE_IDENTITY", os.environ.get("CP_INFRA_IDENTITY"))
                    in {f"ultra-release@{project}.iam.gserviceaccount.com",
                        f"ultra-infra@{project}.iam.gserviceaccount.com"}),
                    "Unexpected ultra identity or project")
        self.env, self.project, self.region = env, project, region
        self.release_id = release_id
        self.os = OSConfig(project, self.os_request)
        self.expires = 0

    def token(self):
        if self.expires <= time.monotonic():
            self.access = access_token()
            self.expires = time.monotonic() + 300
        return self.access

    def os_request(self, path, **kwargs):
        return request(f"https://osconfig.googleapis.com/{path}", self.token(), **kwargs)

    def gce(self, path, **params):
        return request(f"https://compute.googleapis.com/{path}", self.token(), **params)

    def discover(self, fixed=True):
        live = discover(self.gce, self.project, self.region, self.env, fixed=fixed)
        if self.env == "ultra":
            scope = os.environ["CP_RELEASE_BUCKET"]
            channel = "mock" if scope.startswith("ultra-mock-") else "release"
            require(scope.startswith("ultra-") and all(vm["channel"] == channel for vm in live.values()),
                    "Unexpected ultra Runner release channel")
        return live

    def registry(self):
        return registrations(self.env, self.region)

    def api(self, action, **payload):
        endpoint = os.environ["CP_API_URL"].rstrip("/")
        url = urlsplit(endpoint)
        require(url.scheme == "https" and url.hostname == f"api.{self.env}.internal"
                and not any((url.username, url.password, url.path, url.query, url.fragment)),
                "Runner operations require the private API endpoint with TLS")
        from release import private_link
        body = dict(env=self.env, region=self.region, project=self.project, release_id=self.release_id, **payload)
        path = "/internal/runner/release/" + action
        from infra import isolation
        if private_link.active() or isolation.managed():
            result = private_link.api(url, path, os.environ["CP_API_TOKEN"], body)
        else:
            result = request(endpoint + path, os.environ["CP_API_TOKEN"], method="POST", body=body)
        require(result["release_id"] == self.release_id and result["verified"] is True,
                f"Missing API evidence for {action}")
        return result

    def scaler(self, action, **fields):
        from infra import isolation
        command = "cp-scaler"
        managed = isolation.managed()
        if isolation.personal():
            require(os.getenv("CP_SCALER_URL"), "ultra Autoscaler endpoint is not configured (CP_SCALER_URL)")
            endpoint = urlsplit(os.environ["CP_SCALER_URL"])
            require(endpoint.hostname in {"autoscaler.ultra.svc", "autoscaler.ultra.svc.cluster.local",
                                          "autoscaler.ultra.internal", "localhost", "127.0.0.1"},
                    "unexpected ultra scaler endpoint")
            require(os.getenv("CP_SCALER_TOKEN"), "ultra Autoscaler authentication is not configured")
        if isolation.personal() or managed:
            from pathlib import Path
            from release.candidate import digest
            command = os.environ["CP_LOCAL_SCALER"]
            require(digest(Path(command)) == os.environ["CP_LOCAL_SCALER_HASH"], "unverified scaler executable")
        args = [command, action, "--env", self.env, "--region", self.region]
        for key, value in fields.items():
            args.extend(["--" + key.replace("_", "-"), str(value)])
        if managed:
            from jobs.runner_ops import OPTIONS
            from release.private_link import cluster_port
            key = ("READ" if action == "status" else "OPS" if action in OPTIONS else "RELEASE")
            token = os.environ[f"CP_SCALER_{key}_TOKEN"]
            require(len(token) >= 24 and token.strip() == token, "invalid scaler credential")
            with cluster_port("autoscaler-next") as (host, port):
                env = dict(CP_SCALER_TOKEN=token, CP_SCALER_URL=f"http://{host}:{port}")
                return json.loads(subprocess.check_output(args, env=env, timeout=65, stderr=subprocess.PIPE))
        return json.loads(subprocess.check_output(args, timeout=65))
