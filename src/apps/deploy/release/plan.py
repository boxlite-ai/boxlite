"""Content-bound plans and independent approval of one execution."""
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import time

from release import candidate, state

TRUST = Path("/etc/boxlite/cpctrl")
PRINCIPAL = r"[a-zA-Z0-9][a-zA-Z0-9_.@+-]{0,127}"
SECRET = re.compile(r"password|passwd|token|secret|authorization|credential|private.key|connection.string", re.I)
PRIVATE = re.compile(r"(?i)://[^/\s]*@|bearer\s+|-----BEGIN |(?:token|password|secret|api[_-]?key)\s*[=:]"
                     r"|[\w.+-]+@[\w.-]+\.[a-z]{2,}|\b(?:gh[pousr]_|github_pat_|ya29\.|AIza|GOCSPX-)[\w.-]{10,}"
                     r"|\b(?:\d{1,3}\.){3}\d{1,3}\b|\beyJ[\w-]+\.[\w-]+\.[\w-]+")


def sanitize(data):
    if isinstance(data, dict):
        return {sanitize(k): "[redacted]" if SECRET.search(k) else sanitize(v) for k, v in data.items()}
    if isinstance(data, (list, tuple)):
        return [sanitize(v) for v in data]
    if isinstance(data, str) and (PRIVATE.search(data) or candidate.ULTRA_PROJECT and candidate.ULTRA_PROJECT in data):
        return "[redacted]"
    return data


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def digest(obj):
    return hashlib.sha256(canonical(obj)).hexdigest()


def role(component, action):
    if action in ("isolate", "recover", "failover", "simulate-maintenance"):
        return "recovery"
    if component in state.INFRA | {"clickhouse"}:
        return "infra"
    if component == "runner" and action in {
            "reserve", "scale", "auto", "suspend-scale-in", "pause-scale-in", "resume-scale-in", "drain"}:
        return "ops"
    return "release"


def check_request(req):
    for key in ("request_id", "release_id"):
        state.identifier(req[key])
    if req["environment"] != "ultra":
        raise ValueError("ultra only")
    opts = req["options"]
    if not isinstance(opts, dict) or len(canonical(opts)) > 16384 or sanitize(opts) != opts:
        raise ValueError("invalid or sensitive options")
    if "resume" in opts or ("bootstrap" in opts and type(opts["bootstrap"]) is not bool):
        raise ValueError("invalid recovery or bootstrap option")
    if "hpa" in opts and "replicas" in opts:
        raise ValueError("conflicting HPA and replicas")


@dataclass(frozen=True)
class Context:
    directory: Path
    region: str
    actor: str
    session: str
    run: str | None
    tool: dict
    cost_limit: str
    mount: str

    @classmethod
    def load(cls, environment, region):
        env = os.environ
        if (environment != "ultra" or env["CP_ENVIRONMENT"] != environment
                or env["CP_REGION"] != region or env["CP_GCP_PROJECT"] != candidate.ULTRA_PROJECT):
            raise ValueError("execution scope mismatch")
        candidate.match(r"[a-z]+-[a-z]+[0-9]+", region)
        directory = Path(env["CP_STATE_ROOT"]) / environment
        if not directory.is_absolute() or directory.resolve(strict=True) != directory:
            raise ValueError("shared state directory required")
        mount = state.identifier((TRUST / environment / "state-id").read_text().strip())
        actor = candidate.match(PRINCIPAL, env["CP_OPS_ACTOR"])
        session = candidate.match(PRINCIPAL, env["CP_OPS_SESSION"])
        run = None
        if env.get("GITHUB_ACTIONS") == "true":
            run = candidate.match(r"[0-9]+", env["GITHUB_RUN_ID"])
            if (actor != env["GITHUB_ACTOR"] or run != session
                    or env["GITHUB_REPOSITORY"] != "boxlite-ai/boxlite"
                    or env["GITHUB_REF"] not in ("refs/heads/main", "refs/heads/milion-boxes")
                    or env["GITHUB_SHA"] != env["CP_OPS_COMMIT"]):
                raise ValueError("untrusted workflow")
        tool = dict(commit=candidate.match(r"[a-f0-9]{40}", env["CP_OPS_COMMIT"]),
                    sha256=candidate.match(candidate.HASH, env["CP_OPS_SHA256"]),
                    python=env["CP_OPS_PYTHON"])
        ctx = cls(directory, region, actor, session, run, tool,
                  env.get("CP_OPS_COST_LIMIT_USD", ""), mount)
        ctx.check_mount()
        return ctx

    def check_mount(self):
        marker = self.directory / ".state-id"
        if marker.is_symlink() or marker.read_text().strip() != self.mount:
            raise ValueError("wrong shared state volume")

    def audit(self):
        return dict(actor=self.actor, session=self.session, run_id=self.run,
                    entry="actions" if self.run else "manual")

    def scope(self, req):
        component = req["component"]
        identity = "infra" if component in state.INFRA | {"clickhouse"} else "release"
        account = os.environ[f"CP_{identity.upper()}_IDENTITY"]
        if account != f"ultra-{identity}@{candidate.ULTRA_PROJECT}.iam.gserviceaccount.com":
            raise ValueError("wrong execution identity")
        cost = candidate.match(r"(?:0|[1-9][0-9]{0,7})(?:[.][0-9]{1,2})?", self.cost_limit)
        return dict(environment="ultra", project=candidate.ULTRA_PROJECT, region=self.region,
                    account=account, role=role(component, req["action"]), tool=self.tool,
                    cost_limit_usd=cost, mount=self.mount)

    def path(self, plan_id):
        return self.directory / ("plan-" + state.identifier(plan_id) + ".json")

    def load_plan(self, plan_id, expected=None):
        self.check_mount()
        plan = state.read(self.path(plan_id))
        checksum = digest(plan)
        if (plan["version"] != 1 or plan["plan_id"] != plan_id
                or (expected is not None and checksum != expected)):
            raise ValueError("plan digest mismatch")
        check_request(plan["request"])
        if self.scope(plan["request"]) != plan["scope"]:
            raise ValueError("scope, package or cost limit changed")
        return plan, checksum

    def approve(self, plan, checksum, phase, reason):
        """The file transports evidence only. Trust comes from a host-pinned signer."""
        self.check_mount()
        role_name = plan["scope"]["role"]
        if role_name != os.environ.get("CP_OPS_ROLE"):
            raise ValueError("role mismatch")
        approval = self.directory / f"{checksum}.{phase}.json"
        if not approval.is_file() or not Path(str(approval) + ".sig").is_file():
            raise ValueError("signed approval required")
        signed = state.read(approval)
        approver = candidate.match(PRINCIPAL, signed["approver"])
        if approver in (self.actor, plan["created_by"]["actor"]):
            raise ValueError("independent approver required")
        now = int(time.time())
        if (type(signed["expires"]) is not int or not now < signed["expires"] <= now + 3600
                or (phase == "apply" and not plan["created"] <= now < plan["expires"])):
            raise ValueError("expired authorization or plan")
        if not reason.strip() or len(reason.encode()) > 512 or sanitize(reason) != reason or not reason.isprintable():
            raise ValueError("non-sensitive reason required")
        claims = dict(approver=approver, expires=signed["expires"], role=role_name, phase=phase,
                      digest=checksum, reason=reason, actor=self.actor, entry=self.audit()["entry"])
        if claims != signed:
            raise ValueError("approval does not cover this action")
        signers = TRUST / "ultra" / (role_name + ".allowed_signers")
        result = subprocess.run(["ssh-keygen", "-Y", "verify", "-f", str(signers),
                                 "-I", approver, "-n", "boxlite-cpctrl-v1",
                                 "-s", str(approval) + ".sig"], input=canonical(claims),
                                capture_output=True, timeout=10)
        if result.returncode:
            raise ValueError("unverified approval")
        return claims
