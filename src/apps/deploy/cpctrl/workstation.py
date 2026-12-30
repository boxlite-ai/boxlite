"""Single-operator ultra rehearsal. Never shares locks or credentials with CI."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import stat
import subprocess
import sys
import tempfile
import uuid

from infra import isolation
from release import candidate, plan, state

REGION = "us-east5"


def private(path):
    path.mkdir(mode=0o700, exist_ok=True)
    info = path.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
            or info.st_mode & 0o077 or path.resolve() != path):
        raise ValueError("unsafe local state path")
    return path


def account(*, project=None):
    project = isolation.PROJECT if project is None else project
    candidate.match(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
    if any(k.startswith(("CLOUDSDK_", "BOTO_CONFIG", "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH",
                         "GOOGLE_", "GCLOUD_", "GCP_", "PULUMI_")) and v
           for k, v in os.environ.items()):
        raise ValueError("unexpected credential, provider or endpoint override")
    raw = subprocess.check_output([
        "gcloud", "config", "list", "--quiet",
        "--format=json(core.account,core.project,auth,api_endpoint_overrides)"
    ], stderr=subprocess.PIPE, timeout=20)
    config = json.loads(raw)
    core = config.get("core", {})
    if core.get("project") != project or any(config.get("auth", {}).values()) or config.get("api_endpoint_overrides"):
        raise ValueError("select the ultra project and a direct gcloud login")
    email = candidate.match(plan.PRINCIPAL, core.get("account"))
    if "@" not in email or email.endswith(".gserviceaccount.com"):
        raise ValueError("a personal gcloud login is required")
    return email


def operator(email):
    # Do not put personal account names into plans, logs or command output.
    return "operator-" + hashlib.sha256(email.encode()).hexdigest()


def binding(email, tool, mode="read-only"):
    if mode not in ("read-only", "iam"):
        raise ValueError("unknown local operator mode")
    return dict(operator=operator(email), project=isolation.PROJECT, region=REGION, tool=tool, mode=mode)


def verify_local(base, tool, *, with_mode=False):
    path = base / "operator.json"
    if not path.exists():
        raise ValueError("no local operator binding")
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1:
        raise ValueError("unsafe local operator binding")
    email = account()
    data = state.read(path)
    if data != binding(email, tool, data["mode"]):
        raise ValueError("local operator, project or tool changed")
    return (email, data["mode"]) if with_mode else email


def check_host(environment, region):
    if (sys.platform != "darwin" or environment != "ultra" or region != REGION
            or any(os.getenv(k) for k in ("CI", "GITHUB_ACTIONS", "GITHUB_RUN_ID", "CP_STATE_ROOT",
                                          "CP_RELEASE_IDENTITY", "CP_INFRA_IDENTITY", "CP_OPS_ROLE",
                                          "CLOUDSDK_AUTH_ACCESS_TOKEN", "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"))
            or (plan.TRUST / "ultra").exists()):
        raise ValueError("local mode requires an isolated Mac without managed release settings")
    scope = dict(CP_ENVIRONMENT="ultra", CP_GCP_PROJECT=isolation.PROJECT, CP_REGION=REGION)
    if any(os.environ.get(k, value) != value for k, value in scope.items()):
        raise ValueError("foreign deployment scope")
    return scope


class ReadOnly:
    """Local callers have no dispatch, API, OS Config or scaler methods."""
    env = "ultra"
    project = isolation.PROJECT
    region = REGION

    @staticmethod
    def token():
        from release.runner_clients import access_token
        isolation.require_project()
        if (not isolation.workstation.get() or isolation.workstation.get() != os.getenv("CLOUDSDK_CORE_ACCOUNT")
                or os.getenv("CP_REGION") != REGION or os.getenv("CP_ENVIRONMENT") != "ultra"):
            raise ValueError("unbound Mac session")
        return access_token()


class Workstation(plan.Context):
    @classmethod
    def open(cls, environment, region):
        scope = check_host(environment, region)
        base = private(Path.home().resolve() / ".boxlite-cpctrl")
        tool = dict(commit=candidate.match(r"[a-f0-9]{40}", os.environ["CP_OPS_COMMIT"]),
                    sha256=candidate.match(candidate.HASH, os.environ["CP_OPS_SHA256"]),
                    python=os.environ["CP_OPS_PYTHON"])
        email, mode = verify_local(base, tool, with_mode=True)
        directory = private(base / "ultra")
        os.environ.update(**scope, CLOUDSDK_CORE_ACCOUNT=email, CP_PULUMI_ORG="organization")
        if mode == "iam":
            if os.getenv("CP_OPS_ISOLATED") != "1":
                raise ValueError("verified launcher required")
            writes = private(directory / "iam")
            marker = writes / ".state-id"
            if not marker.exists():
                with marker.open("x") as file:
                    file.write(str(uuid.uuid4()))
            if marker.is_symlink():
                raise ValueError("unexpected state link")
            return Operator(writes, REGION, operator(email), str(uuid.uuid4()), None, tool, "20",
                            state.identifier(marker.read_text().strip()))
        return cls(directory, REGION, operator(email), str(uuid.uuid4()), None, tool, "0", "read-only")

    def audit(self):
        return dict(super().audit(), entry="local-ultra")

    def scope(self, req):
        if (req["environment"], req["component"], req["action"], req["options"]) != (
                "ultra", "network", "apply", {"bootstrap": True}):
            raise ValueError("this installation only previews the ultra network")
        return dict(environment="ultra", region=REGION, entry="local-ultra", mode="read-only")

    def approve(self, *args, **kwargs):
        raise ValueError("read-only local binding")


class Operator(plan.Context):
    """Personal IAM only. Managed hosts retain their signed-approval policy."""

    def audit(self):
        return dict(super().audit(), entry="mac-iam")

    def scope(self, req):
        from release.lifecycle import current
        run_id = current(self)["id"]
        if req["environment"] != "ultra" or req["component"] == "all":
            raise ValueError("one ultra component required")
        if req["component"] in state.INFRA and req["action"] == "apply":
            raise ValueError("use env create for provisioning")
        return dict(environment="ultra", project=isolation.PROJECT, region=REGION, tool=self.tool,
                    role=plan.role(req["component"], req["action"]), mount=self.mount,
                    account=self.actor, generation=run_id)

    def approve(self, doc, checksum, phase, reason):
        import time
        from release.lifecycle import authorize
        self.check_mount()
        if (doc["created_by"]["actor"] != self.actor or plan.digest(doc) != checksum
                or not reason.strip() or len(reason.encode()) > 512 or not reason.isprintable()
                or plan.sanitize(reason) != reason or phase not in ("apply", "resume")
                or (phase == "apply" and not doc["created"] <= time.time() < doc["expires"])):
            raise ValueError("invalid local intent")
        authorize(self, doc["request"]["component"])
        return dict(approver=self.actor)


def preview_network(ctx, client, req):
    """An empty file backend cannot read or update a shared Stack."""
    from infra import run
    from release import dispatch
    ctx.scope(req)
    if dispatch.source() != (req["tag"], req["sha256"]):
        raise ValueError("infra source mismatch")
    # Pulumi may update its local stack configuration on init. Use only the
    # disposable verified source copy, never a developer's Pulumi YAML.
    if os.environ.get("CP_OPS_ISOLATED") != "1" or (run.ROOT / "network").is_relative_to(Path.cwd()):
        raise ValueError("use the verified cpctrl launcher")
    with tempfile.TemporaryDirectory(prefix="cpctrl-plan-") as tmp:
        root = Path(tmp).resolve()
        os.environ.update(PULUMI_BACKEND_URL=root.as_uri(), PULUMI_CONFIG_PASSPHRASE=secrets.token_hex(32),
                          PULUMI_SKIP_UPDATE_CHECK="true", PULUMI_DISABLE_AUTOMATIC_PLUGIN_ACQUISITION="true",
                          GOOGLE_OAUTH_ACCESS_TOKEN=client.token())
        run.cli("ultra", "network", ["stack", "init", "--no-select"])
        result = run.execute("ultra", "network", "preview")
    if not result["resources"] or any(op != "create" for op, _ in result["resources"]):
        raise ValueError("unexpected changes on isolated empty stack")
    return dict(status="PLANNED", mode="read-only", backend="temporary", executable=False,
                component="network", environment="ultra", **result)
