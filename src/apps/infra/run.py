"""Explicitly scoped Pulumi invocation. The release entry point owns the environment lock."""
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
DEPENDENCIES = {
    "network": (),
    "gke": ("network",),
    "alloydb": ("network",),
    "valkey": ("network",),
    "runner-infra": ("network",),
    "observability": ("network", "gke"),
}


def scope(environment, module):
    if environment not in {"dev", "stage", "prod"} or module not in DEPENDENCIES:
        raise ValueError("unknown control-plane environment or module")
    if os.environ["CP_ENVIRONMENT"] != environment:
        raise ValueError("deployment identity belongs to another environment")
    org = os.environ["CP_PULUMI_ORG"]
    if not re.fullmatch(r"[\w-]+", org):
        raise ValueError("invalid Pulumi organization")
    return f"{org}/cp-{module}/{environment}"


def validate(environment, module, data):
    if (data.get("environment") != environment or data.get("module") != module
            or data.get("project") != os.environ["CP_GCP_PROJECT"]
            or not data.get("region") or data["region"] != os.environ["CP_REGION"]):
        raise ValueError(f"{module} does not belong to this environment")
    return data


def cli(env, module, args):
    stack = scope(env, module)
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


def outputs(environment: str) -> dict:
    return {module: read(environment, module) for module in DEPENDENCIES}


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
        result = {"changes": preview.get("changeSummary", {}),
                  "resources": [(s["op"], s["urn"]) for s in steps if s["op"] != "same"]}
        if action == "apply":
            cli(env, module, ["up", "--yes", "--skip-preview", "--plan", plan])
            result["outputs"] = read(env, module)
        return result


def run(request: dict, manifest: dict, stacks: dict) -> dict:
    env = request["environment"]
    action, module = request["action"], request["component"]
    if action not in {"preview", "apply"}:
        raise ValueError("expected preview or apply")
    selected = set(DEPENDENCIES) if module == "all" else {module}
    for target in selected:
        scope(env, target)
    for key, data in stacks.items():
        if key in DEPENDENCIES:
            validate(env, key, data)
    if request.get("options", {}).get("bootstrap") is True and action == "apply":
        if module != "all":
            raise ValueError("bootstrap requires all six new Stack names")
        for key in sorted(selected):
            names = json.loads(cli(env, key, ["stack", "ls", "--json",
                "--fully-qualify-stack-names", "--organization", os.environ["CP_PULUMI_ORG"]]))
            if scope(env, key) not in {item["name"] for item in names}:
                cli(env, key, ["stack", "init", "--no-select"])
    completed, failed = {}, {}
    # Resume an interrupted initialization only after a fresh readback of each
    # completed Stack. A new request always previews its selected scope.
    previous = request.get("options", {}).get("resume", {})
    if previous:
        if (module != "all" or action != "apply"
                or previous["request_id"] != request["request_id"]
                or previous["environment"] != env or previous["sha256"] != request["sha256"]):
            raise ValueError("resume must match the interrupted initialization")
        for key, entry in previous["completed"].items():
            if entry["outputs"] != read(env, key):
                raise ValueError("Stack changed since interruption")
            completed[key] = entry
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
                                   if selected.intersection(deps) and key not in selected),
              "status": "failed" if failed or pending else "succeeded"}
    if failed or pending:
        raise RuntimeError(json.dumps(result, sort_keys=True))
    return result
