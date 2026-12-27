"""Read-only IAM diagnostics. Runs inside a pinned Autoscaler container.

Only permission names and booleans leave the Pod. The workload metadata
token never crosses the Kubernetes API or enters the process arguments.
"""
import json
import sys
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def probe(checks):
    client = build_opener(NoRedirect(), ProxyHandler({}))
    req = Request("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
                  headers={"Metadata-Flavor": "Google"})
    with client.open(req, timeout=5) as response:
        if response.headers.get("Metadata-Flavor") != "Google":
            raise ValueError("unverified metadata")
        token = json.loads(response.read(16384))["access_token"]
    result = {}
    for key, (url, permissions) in checks.items():
        if url.startswith("https://storage.googleapis.com/storage/v1/b/") and url.endswith("/iam/testPermissions"):
            url += "?" + urlencode({"permissions": permissions}, doseq=True)
            body = None
        elif url.startswith(("https://compute.googleapis.com/compute/v1/projects/",
                             "https://cloudresourcemanager.googleapis.com/v1/projects/",
                             "https://iam.googleapis.com/v1/projects/")) and url.endswith("testIamPermissions"):
            body = json.dumps({"permissions": permissions}).encode()
        else:
            raise ValueError("unexpected IAM endpoint")
        req = Request(url, data=body,
                      headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
        with client.open(req, timeout=8) as response:
            granted = json.loads(response.read(65536)).get("permissions", [])
        result[key] = sorted(set(permissions).intersection(granted))
    return result


if __name__ == "__main__":
    try:
        print(json.dumps(probe(json.loads(sys.argv[1]))))
    except Exception:
        sys.exit("workload IAM verification failed")
