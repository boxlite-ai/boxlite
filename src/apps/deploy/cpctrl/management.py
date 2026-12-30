"""One explicitly selected, private ultra GCE operator with an attached VM identity."""
from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import platform
import tempfile
import uuid
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

from cpctrl.workstation import REGION, private
from infra import isolation
from release import candidate, lifecycle, managed_network, plan, state


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def metadata(key):
    url = "http://metadata.google.internal/computeMetadata/v1/" + key
    request = Request(url, headers={"Metadata-Flavor": "Google"})
    with build_opener(ProxyHandler({}), NoRedirect()).open(request, timeout=5) as response:
        raw = response.read(513)
        if response.status != 200 or response.headers.get("Metadata-Flavor") != "Google" or not 0 < len(raw) <= 512:
            raise ValueError("unverified instance metadata")
        return raw.decode("ascii")


def verify_host():
    isolation.require_project()
    if (platform.system() != "Linux" or platform.machine() != "x86_64" or os.getuid() == 0
            or os.getenv("CP_OPS_ISOLATED") != "1" or os.getenv("CP_REGION") != REGION
            or os.getenv("CP_ENVIRONMENT") != "ultra"
            or os.getenv("CP_STATE_ROOT") != str(isolation.MANAGEMENT_ROOT)
            or any(value for key, value in os.environ.items() if key.startswith(
                ("GITHUB_", "GOOGLE_", "CLOUDSDK_", "PULUMI_", "BOTO_", "GCP_", "GCLOUD_"))
                or key in {"CI", "CP_PERSONAL_RUN", "CP_LOCAL_RUN", "CP_MANAGED_RUN", "CP_BOUND_NETWORK",
                           "CP_RELEASE_IDENTITY", "CP_INFRA_IDENTITY", "CP_ULTRA_KUBE_PROXY_PORT"})
            or isolation.workstation.get() or isolation.writer.get()):
        raise ValueError("verified isolated Linux management launcher required")
    expected = {"project/project-id": isolation.PROJECT, "instance/name": "ultra-management",
                "instance/service-accounts/default/email": "ultra-management" + isolation.DOMAIN,
                "instance/network-interfaces/0/ip": os.environ["CP_ULTRA_MANAGEMENT_IP"]}
    if any(metadata(key) != value for key, value in expected.items()):
        raise ValueError("foreign VM, IP or execution identity")
    candidate.match(r"us-east5-[abc]", metadata("instance/zone").split("/")[-1])
    return metadata("instance/id")


LOGIN_UID = Path("/proc/self/loginuid")


def login_uid():
    # The Linux audit login UID survives sudo. Neither the shared cpctrl UID
    # nor a username supplied by the caller identifies the SSH session.
    raw = LOGIN_UID.read_text(encoding="ascii").strip()
    if (not raw.isdecimal() or not 0 < int(raw) < 2**32 - 1
            or int(raw) == os.getuid() or str(int(raw)) != raw):
        raise ValueError("individual OS Login session required")
    return int(raw)


@dataclass(frozen=True)
class Managed(plan.Context):
    operator_uid: int

    def audit(self):
        return dict(super().audit(), entry="managed-iam", operator_uid=self.operator_uid)

    def scope(self, req):
        record = lifecycle.current(self)
        if (req["environment"] != "ultra" or req["component"] in {"all", "network"}
                or req["component"] in state.INFRA and req["action"] == "apply"
                or req["action"] == "mock-smoke" or (req.get("tag") or "").startswith("mock-")):
            raise ValueError("management plans require one native component")
        return dict(super().scope(req), generation=record["id"])

    def approve(self, doc, checksum, phase, reason):
        # Bind the same IAM operator, tool, generation and short-lived plan as
        # the workstation, without classifying the VM as a personal session.
        from cpctrl.workstation import Operator
        if not isolation.managed() or self.scope(doc["request"]) != doc["scope"]:
            raise ValueError("management scope changed")
        if phase == "apply" and doc["created_by"].get("operator_uid") != self.operator_uid:
            raise ValueError("apply requires the operator who created the plan")
        return Operator.approve(self, doc, checksum, phase, reason)


@contextmanager
def session(args):
    if args.env not in (None, "ultra") or args.region not in (None, REGION):
        raise ValueError("ultra management scope required")
    args.env, args.region = "ultra", REGION
    instance = verify_host()
    operator = login_uid()
    actor = "management-" + managed_network.fingerprint(instance)
    directory = private(isolation.MANAGEMENT_ROOT / "ultra")
    marker = directory / ".state-id"
    if not marker.exists():
        with marker.open("x") as stream:
            stream.write(str(uuid.uuid4()))
    if marker.is_symlink():
        raise ValueError("unexpected state link")
    mount = state.identifier(marker.read_text().strip())
    tool = dict(commit=candidate.match(r"[a-f0-9]{40}", os.environ["CP_OPS_COMMIT"]),
                sha256=candidate.match(candidate.HASH, os.environ["CP_OPS_SHA256"]),
                package=candidate.match(candidate.HASH, os.environ["CP_MANAGEMENT_SHA256"]),
                python=os.environ["CP_OPS_PYTHON"])
    ctx = Managed(directory, REGION, actor, str(uuid.uuid4()), None, tool,
                  os.getenv("CP_OPS_COST_LIMIT_USD", "20"), mount, operator)
    component = getattr(args, "component", None)
    if args.command in ("apply", "resume"):
        if not args.digest or args.drill:
            raise ValueError("pinned management plan required")
        component = state.read(ctx.path(args.plan_id))["request"]["component"]
    if args.command == "operation":
        intent = state.read(ctx.directory / f"intent-{state.identifier(args.request_id)}.json")
        component = intent["request"]["component"]
    infra = (args.command == "env" and getattr(args, "verb", None) != "deliver"
             or args.command == "preflight" or component in state.INFRA | {"clickhouse"})
    before = os.environ.copy()
    token = isolation.management.set(actor)
    try:
        # Do not reuse any operator gcloud profile or cached user token on disk.
        with tempfile.TemporaryDirectory(prefix="cpctrl-gcloud-") as config:
            os.environ.update(CLOUDSDK_CONFIG=config, CLOUDSDK_CORE_PROJECT=isolation.PROJECT,
                              CLOUDSDK_CORE_ACCOUNT="ultra-management" + isolation.DOMAIN,
                              CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT=(
                                  "ultra-infra" if infra else "ultra-release") + isolation.DOMAIN,
                              CP_INFRA_IDENTITY="ultra-infra" + isolation.DOMAIN,
                              CP_RELEASE_IDENTITY="ultra-release" + isolation.DOMAIN,
                              CP_PULUMI_ORG="organization")
            yield ctx, instance
    finally:
        isolation.management.reset(token)
        os.environ.clear()
        os.environ.update(before)


def invoke(args):
    from cpctrl.cli import execute
    with session(args) as (ctx, instance):
        if args.command == "env":
            if args.verb == "publisher":
                with state.locked(ctx.directory) as fence:
                    record = lifecycle.current(ctx)
                    if record["phase"] != "ready" or (ctx.directory / "active.json").exists():
                        raise ValueError("idle attached generation required")
                    lifecycle.Cloud(lifecycle.token()).check_network(record["id"], record["network"])
                    disks = [candidate.match("[1-9][0-9]*", os.environ["CP_MANAGEMENT_" + role + "_ID"])
                             for role in ("BOOT", "WORK")]
                    if (disks[0] == disks[1] or metadata("instance/attributes/cp-pack-generation") != record["id"]
                            or metadata("instance/disks/1/device-name") != "ultra-management-work"):
                        raise ValueError("management disks or generation changed")
                    fence()
                    return dict(status="VERIFIED", generation=record["id"], instance=instance, disks=disks,
                                zone=metadata("instance/zone").split("/")[-1], commit=ctx.tool["commit"],
                                sha256=ctx.tool["sha256"], bucket_sha256=plan.digest(record["bucket"]))
            if args.verb == "deliver":
                if args.management_generation is not None or args.management_zone is not None:
                    raise ValueError("management coordinates belong on the workstation")
                from release import native_delivery
                return native_delivery.witness(ctx, args.plan_id, args.request_id)
            if args.verb == "import-network":
                return managed_network.attach(ctx, instance)
            if args.verb == "test":
                from release import checks
                return checks.execute(ctx, args.check, args.jobs or 2, args.plan_sizing)
            if (args.verb not in {"create", "status", "recover", "destroy"}
                    or getattr(args, "rehearsal_release", None)):
                raise ValueError("unsupported managed lifecycle operation")
            return lifecycle.manage(ctx, args.verb, getattr(args, "module", None),
                                    workers=getattr(args, "jobs", None) or 2,
                                    keep_network=getattr(args, "keep_network", False),
                                    complete_rbac=getattr(args, "complete_rbac", False),
                                    complete_telemetry=getattr(args, "complete_telemetry", False))
        if args.command == "operator-view" and args.request_id:
            # A read-only receipt lookup must still work after the deploy IAM
            # window closes. Scope is checked against the local generation.
            return execute(args, ctx)
        if args.command == "operator-view" and (args.doctor or args.component):
            from release import release_permissions
            failures = release_permissions.inspect(ctx, args.component)
            if failures:
                return dict(status="BLOCKED", reasons=["RELEASE_IAM_UNCONFIRMED"],
                            identity="ultra-release", access=failures)
        elif args.command not in ("preflight", "capabilities", "show", "release"):
            lifecycle.connect(ctx)
        return execute(args, ctx)
