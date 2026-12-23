"""Explicitly scoped Pulumi invocation. The release entry point owns the environment lock."""
from concurrent.futures import ThreadPoolExecutor, as_completed
from graphlib import TopologicalSorter
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from infra import isolation
from infra.isolation import namespace as namespace

ROOT = Path(__file__).resolve().parent
DEPENDENCIES = {
    "network": (),
    "gke": ("network",),
    "alloydb": ("network",),
    "valkey": ("network",),
    "runner-infra": ("network",),
    "observability": ("network", "gke"),
}


def discover():
    """Read the project catalog. An absent Stack is never provisioned implicitly."""
    declared = set()
    for path in ROOT.glob("*/Pulumi.*.yaml"):
        module = path.parent.name
        env = path.name.removeprefix("Pulumi.").removesuffix(".yaml")
        if (not re.fullmatch(r"[a-z][a-z0-9-]*", env) or module not in DEPENDENCIES
                or not path.with_name("Pulumi.yaml").is_file() or path.is_symlink()):
            raise ValueError(f"invalid or unregistered Stack declaration: {path.name}")
        declared.add((env, module))
    if not declared or set(DEPENDENCIES) != {m for _, m in declared}:
        raise ValueError("missing project declarations")
    TopologicalSorter(DEPENDENCIES).prepare()
    for env, module in declared:
        if any((env, dep) not in declared for dep in DEPENDENCIES[module]):
            raise ValueError(f"undeclared dependency of {module}/{env}")
    return sorted(declared)


def scope(environment, module):
    if (environment, module) not in discover():
        raise ValueError("unknown control-plane environment or module")
    if os.environ["CP_ENVIRONMENT"] != environment:
        raise ValueError("deployment identity belongs to another environment")
    if environment == isolation.ENV:
        isolation.require_project()
    org = os.environ["CP_PULUMI_ORG"]
    if not re.fullmatch(r"[\w-]+", org):
        raise ValueError("invalid Pulumi organization")
    return f"{org}/cp-{module}/{environment}"


def validate(environment, module, data):
    if (data.get("environment") != environment or data.get("module") != module
            or data.get("project") != os.environ["CP_GCP_PROJECT"]
            or not data.get("region") or data["region"] != os.environ["CP_REGION"]):
        raise ValueError(f"{module} does not belong to this environment")
    if environment == isolation.ENV:
        isolation.check_outputs(module, data)
    return data


def cli(env, module, args):
    stack = scope(env, module)
    if env == isolation.ENV and args[:2] != ["stack", "output"]:
        isolation.require_infra_identity()
    command = ["pulumi", *args, "--non-interactive"]
    if args[:2] == ["stack", "init"]:
        command.insert(3, stack)
    elif args[:2] != ["stack", "ls"]:
        command += ["--stack", stack]
    process = dict(os.environ, PYTHONPATH=str(ROOT.parent), PULUMI_EXPERIMENTAL="true")
    process.pop("PULUMI_ENABLE_STREAMING_JSON_PREVIEW", None)
    result = subprocess.run(command, cwd=ROOT / module, check=True,
                            stdout=subprocess.PIPE, text=True, timeout=3600, env=process)
    return result.stdout


def read(env, module):
    return validate(env, module, json.loads(cli(env, module, ["stack", "output", "--json"])))


def outputs(environment: str, modules=None) -> dict:
    selected = ({key for env, key in discover() if env == environment}
                if modules is None else set(modules))
    if not selected:
        raise ValueError("no Stack declarations for environment")
    for key in selected:
        scope(environment, key)
    return {module: read(environment, module) for module in sorted(selected)}


def execute(env, module, action):
    # Saved plans contain provider inputs. Never place one in the release log.
    with tempfile.TemporaryDirectory(prefix="cp-infra-") as directory:
        plan = str(Path(directory) / "preview")
        preview = json.loads(cli(env, module, [
            "preview", "--json", "--diff", "--save-plan", plan
        ]))
        steps = preview.get("steps", [])
        safe = {"same", "create", "update", "read"}
        summary = preview.get("changeSummary", {})
        if (not steps and (not summary or set(summary) - {"same"})) or set(summary) - safe:
            raise ValueError("incomplete or destructive Pulumi preview")
        for step in steps:
            urn = step["urn"]
            if not urn.startswith(f"urn:pulumi:{env}::cp-{module}::"):
                raise ValueError("unexpected Pulumi project in preview")
            if "gcp:compute/instance:Instance" in urn or step["op"] not in safe:
                raise ValueError(f"refusing destructive change or VM adoption in {module}")
            if env == isolation.ENV:
                isolation.check_step(step)
        result = {"changes": preview.get("changeSummary", {}),
                  "resources": [(s["op"], s["urn"]) for s in steps if s["op"] != "same"]}
        if action == "apply":
            cli(env, module, ["up", "--yes", "--skip-preview", "--plan", plan])
            result["outputs"] = read(env, module)
        return result


def prerequisites(module):
    upstream = set(DEPENDENCIES[module])
    for dep in DEPENDENCIES[module]:
        upstream.update(prerequisites(dep))
    return upstream


def initialize(env, selected, target, completed):
    # Bootstrap a partial ultra graph without re-applying an upstream Stack
    # already owned by a prior release. Never infer "missing" from a failed read.
    names = {}
    for key in sorted(selected - completed.keys()):
        rows = json.loads(cli(env, key, ["stack", "ls", "--json",
            "--fully-qualify-stack-names", "--organization", os.environ["CP_PULUMI_ORG"]]))
        names[key] = scope(env, key) in {item["name"] for item in rows}
    for key, exists in names.items():
        if exists and target != "all" and key != target:
            data = json.loads(cli(env, key, ["stack", "output", "--json"]))
            if data != {}:
                completed[key] = {"outputs": validate(env, key, data), "reused": True}
    for key, exists in names.items():
        if not exists:
            cli(env, key, ["stack", "init", "--no-select"])


def run(request: dict, manifest: dict, stacks: dict) -> dict:
    env = request["environment"]
    action, module = request["action"], request["component"]
    if action not in {"preview", "apply"}:
        raise ValueError("expected preview or apply")
    declared = {key for stage, key in discover() if stage == env}
    selected = declared if module == "all" else {module}
    if not selected or not selected <= declared:
        raise ValueError("unknown control-plane environment or module")
    options = request.get("options", {})
    if env == isolation.ENV and not request.get("release_id"):
        raise ValueError("ultra requires explicit release ownership")
    bootstrap = options.get("bootstrap") is True and action == "apply"
    if bootstrap and module != "all":
        if env != isolation.ENV:
            raise ValueError("partial bootstrap is only supported for ultra")
        selected.update(prerequisites(module))
    for target in selected:
        scope(env, target)
    for key, data in stacks.items():
        if key in DEPENDENCIES:
            validate(env, key, data)
    completed, failed = {}, {}
    # Check the receipt and every successful branch BEFORE any stack init.
    previous = options.get("resume", {})
    if previous:
        if (action != "apply" or (module != "all" and env != isolation.ENV)
                or previous["request_id"] != request["request_id"]
                or previous["environment"] != env or previous["sha256"] != request["sha256"]
                or not previous["completed"].keys() <= selected
                or (env == isolation.ENV and (previous.get("component") != module
                    or previous.get("selected") != sorted(selected)
                    or previous.get("release_id") != request["release_id"]))):
            raise ValueError("resume must match the interrupted initialization")
        for key, entry in previous["completed"].items():
            if entry["outputs"] != read(env, key):
                raise ValueError("Stack changed since interruption")
            completed[key] = entry
    if bootstrap:
        initialize(env, selected, module, completed)
    existing = set()
    for key in selected:
        for upstream in set(DEPENDENCIES[key]) - selected:
            read(env, upstream)
            existing.add(upstream)
    pending = selected - completed.keys()
    with ThreadPoolExecutor(max_workers=4) as executor:
        while ready := {key for key in pending if set(DEPENDENCIES[key]) <= completed.keys() | existing}:
            jobs = {executor.submit(execute, env, key, action): key for key in ready}
            for job in as_completed(jobs):
                key = jobs[job]
                try:
                    completed[key] = job.result()
                except (ValueError, KeyError, OSError, subprocess.SubprocessError) as exc:
                    failed[key] = str(exc)
            pending -= ready
    result = {"request_id": request["request_id"], "environment": env,
              "sha256": request["sha256"], "completed": completed,
              "failed": failed, "blocked": sorted(pending),
              "downstream": sorted(key for key, deps in DEPENDENCIES.items()
                                   if key in declared and selected.intersection(deps) and key not in selected),
              "status": "failed" if failed or pending else "succeeded"}
    if env == isolation.ENV:
        result.update(component=module, selected=sorted(selected), release_id=request["release_id"])
    if failed or pending:
        raise RuntimeError(json.dumps(result, sort_keys=True))
    return result
