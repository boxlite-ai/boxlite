"""OS Config assignments scoped by zone, release, direction and exact hosts."""

import hashlib
import json
import re
from concurrent.futures import ThreadPoolExecutor

from release.discovery import require


def assignment_id(release, key, env=None):
    prefix = "ultra-next-" if env == "ultra" else "cp-next-"
    return prefix + hashlib.sha256(json.dumps([release, key]).encode()).hexdigest()[:28]


def policy(artifact, groups, seconds):
    digest = artifact["binary_digest"]
    package = artifact["package_uri"]
    checksum = artifact["package_sha256"]
    require(re.fullmatch("sha256:[a-f0-9]{64}", digest)
            and re.fullmatch("[a-f0-9]{64}", checksum)
            and re.fullmatch("gs://[a-z0-9.-]+/[a-zA-Z0-9_./-]+", package)
            and ".." not in package and len(package) <= 650, "Invalid Runner artifact reference")
    require(groups and all(len(g["labels"]) == 5 and all(g["labels"].values()) for g in groups),
            "Refusing incomplete instance selectors")
    check = ("pid=$(systemctl show -p MainPID --value runner-next.service) && "
             'test "$pid" -gt 0 && systemctl is-active --quiet runner-next.service && '
             f'echo "{digest[7:]}  /proc/$pid/exe" | sha256sum -c - && exit 100\nexit 101')
    enforce = f"/opt/boxlite/bin/install-runner-next {package} {checksum} {digest} && exit 100\nexit 1"
    resource = {"id": "runner-next", "exec": {
        "validate": {"interpreter": "SHELL", "script": check},
        "enforce": {"interpreter": "SHELL", "script": enforce}}}
    return {
        "osPolicies": [{"id": "runner-next", "mode": "ENFORCEMENT",
                        "resourceGroups": [{"resources": [resource]}]}],
        "instanceFilter": {"inclusionLabels": groups},
        "rollout": {"disruptionBudget": {"fixed": len(groups)}, "minWaitDuration": f"{seconds}s"},
    }


class OSConfig:
    def __init__(self, project, request):
        self.project = project
        self.request = request

    def path(self, batch):
        return f"v1/projects/{self.project}/locations/{batch['zone']}"

    def assignment(self, batch):
        return f"{self.path(batch)}/osPolicyAssignments/{batch['assignment']}"

    def send(self, batch):
        return self.request(f"{self.path(batch)}/osPolicyAssignments", method="POST",
                            body=batch["policy"], osPolicyAssignmentId=batch["assignment"])["name"]

    def inspect(self, batch):
        current = self.request(self.assignment(batch), missing=True)
        if current is None:
            return None
        if batch.get("retiring") and current.get("deleted"):
            return current
        expected = batch["policy"]
        for field in ("instanceFilter", "osPolicies", "rollout"):
            require(current[field] == expected[field], f"Unexpected assignment {field}")
        revision = current["revisionId"]
        require(revision and batch.get("revision", revision) == revision, "OS Config revision changed")
        return current

    def compliant(self, batch):
        current = self.inspect(batch)
        if current:
            require(current.get("rolloutState") not in ("FAILED", "CANCELLED"), "OS Config rollout failed")
        if not current or current["rolloutState"] != "SUCCEEDED":
            return None
        revision = current["revisionId"]

        def check(vm_id):
            assignment = batch["assignment"]
            report = self.request(f"{self.path(batch)}/instances/{vm_id}/osPolicyAssignments/{assignment}/report",
                                  missing=True)
            if not report or not report["osPolicyAssignment"].endswith(f"/{assignment}@{revision}"):
                return False
            states = report["osPolicyCompliances"]
            require(all(s["complianceState"] != "NON_COMPLIANT" for s in states),
                    f"Noncompliant Runner {vm_id}")
            return (len(states) == 1 and states[0]["osPolicyId"] == "runner-next"
                    and states[0]["complianceState"] == "COMPLIANT")

        with ThreadPoolExecutor(max_workers=12) as pool:
            if all(pool.map(check, batch["ids"])):
                return revision
        return None

    def retire(self, batch):
        return self.request(self.assignment(batch), method="DELETE")["name"]
