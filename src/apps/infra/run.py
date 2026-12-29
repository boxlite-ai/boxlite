"""Explicitly scoped Pulumi invocation. The release entry point owns the environment lock."""
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import ExitStack, contextmanager
from contextvars import copy_context
from graphlib import TopologicalSorter
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile

from infra import isolation
from infra.isolation import namespace as namespace

ROOT = Path(__file__).resolve().parent
REPOSITORY = Path(__file__).absolute().parents[3].resolve()
DEPENDENCIES = {
    "network": (),
    "gke": ("network",),
    "alloydb": ("network",),
    "valkey": ("network",),
    "runner-infra": ("network",),
    "observability": ("network", "gke"),
}


@contextmanager
def _directory(name, *children, parent=None):
    # Pin each directory before reading its children. A path replacement
    # during enumeration cannot redirect later operations.
    with ExitStack() as opened:
        for part in (name, *children):
            parent = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            opened.callback(os.close, parent)
        yield parent


def _regular_stack_files(folder, name):
    stack = os.stat(name, dir_fd=folder, follow_symlinks=False)
    try:
        project = os.stat("Pulumi.yaml", dir_fd=folder, follow_symlinks=False)
    except FileNotFoundError:
        return False
    return stat.S_ISREG(stack.st_mode) and stat.S_ISREG(project.st_mode)


def _strict_catalog():
    # Path.glob skips unreadable directories. Read all metadata before
    # validating any declaration so an invalid project cannot mask an I/O error.
    stacks = []
    with _directory(REPOSITORY, *ROOT.relative_to(REPOSITORY).parts) as root, os.scandir(root) as modules:
        for module in modules:
            if not module.is_dir(follow_symlinks=False):
                continue
            with _directory(module.name, parent=root) as folder, os.scandir(folder) as files:
                for entry in files:
                    path = Path(module.name) / entry.name
                    if path.match("Pulumi.*.yaml"):
                        stacks.append((path, _regular_stack_files(folder, entry.name)))
    return stacks


def discover(*, strict=False):
    """Read the project catalog. An absent Stack is never provisioned implicitly."""
    # Only the offline report distinguishes I/O errors from missing declarations.
    stacks = _strict_catalog() if strict else (
        (path, path.with_name("Pulumi.yaml").is_file() and not path.is_symlink())
        for path in ROOT.glob("*/Pulumi.*.yaml")
    )
    declared = set()
    for path, valid in stacks:
        module = path.parent.name
        env = path.name.removeprefix("Pulumi.").removesuffix(".yaml")
        if not re.fullmatch(r"[a-z][a-z0-9-]*", env) or module not in DEPENDENCIES or not valid:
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
    local = isolation.workstation.get() is not None
    if not local and env == isolation.ENV and args[:2] != ["stack", "output"]:
        isolation.require_infra_identity()
    personal = isolation.personal()
    managed = isolation.managed()
    if managed or personal:
        from release.lifecycle import check_backend
        check_backend(env, module, args)
    if local and not personal and (env != "ultra" or module != "network" or os.getenv("CP_REGION") != "us-east5" or
                  os.getenv("CLOUDSDK_CORE_ACCOUNT") != isolation.workstation.get() or
                  not os.environ.get("PULUMI_BACKEND_URL", "").startswith("file:///") or
                  not (args == ["stack", "init", "--no-select"] or args[:1] == ["preview"])):
        raise ValueError("read-only ultra network preview required")
    command = ["pulumi", *args, "--non-interactive"]
    if args[:2] == ["stack", "init"]:
        command.insert(3, stack)
    elif args[:2] != ["stack", "ls"]:
        command += ["--stack", stack]
    process = dict(os.environ, PYTHONPATH=str(ROOT.parent), PULUMI_EXPERIMENTAL="true")
    process.pop("PULUMI_ENABLE_STREAMING_JSON_PREVIEW", None)
    process.pop("CP_PERSONAL_RUN", None)
    process.pop("CP_MANAGED_RUN", None)
    if personal:
        process["CP_PERSONAL_RUN"] = os.environ["CP_LOCAL_RUN"]
    if managed:
        process["CP_MANAGED_RUN"] = os.environ["CP_LOCAL_RUN"]

    result = subprocess.run(command, cwd=ROOT / module, check=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE if local or managed else None,
                            text=True, timeout=180 if local and not personal else 3600, env=process)
    return result.stdout


def read(env, module):
    if module == "network" and isolation.managed():
        return managed_network(env)
    return validate(env, module, json.loads(cli(env, module, ["stack", "output", "--json"])))


def managed_network(env):
    """Read the Mac's verified network outputs, never a mutable network checkpoint."""
    if env != "ultra":
        raise ValueError("invalid management network")
    return validate(env, "network", json.loads(os.environ["CP_BOUND_NETWORK"]))


def stack_reads(modules, inspect):
    """Run independent reads in a managed session, preserving its identity."""
    ordered = sorted(modules)
    if len(ordered) < 2 or not isolation.managed():
        return {key: inspect(key) for key in ordered}
    # Limit simultaneous Pulumi processes on the two-core management VM.
    with ThreadPoolExecutor(max_workers=2) as executor:
        jobs = {key: executor.submit(copy_context().run, inspect, key) for key in ordered}
        return {key: job.result() for key, job in jobs.items()}


def outputs(environment: str, modules=None) -> dict:
    selected = ({key for env, key in discover() if env == environment}
                if modules is None else set(modules))
    if not selected:
        raise ValueError("no Stack declarations for environment")
    for key in selected:
        scope(environment, key)
    return stack_reads(selected, lambda key: read(environment, key))


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"),
                                     allow_nan=False).encode()).hexdigest()


class UnconfirmedApply(RuntimeError):
    """A Pulumi update may have reached the provider."""


def _check_reference(module, urn, states):
    # Pulumi reads StackReferences as external resources. Only a declared
    # prerequisite in the same organization and environment may be external.
    kind = "pulumi:pulumi:StackReference"
    allowed = {scope(isolation.ENV, dep) for dep in DEPENDENCIES[module]}
    name = states[0].get("id")
    if (name not in allowed or urn != f"urn:pulumi:{isolation.ENV}::cp-{module}::{kind}::{name}"
            or any(s.get("external") is not True or s.get("type") != kind
                   or s.get("inputs") != {"name": name} for s in states)):
        raise ValueError("unexpected external refresh resource")


# Stack export uses Pulumi's signed-value envelope for encrypted inputs.
# JSON preview replaces just those values with a literal redaction.
_SECRET_FIELDS = {
    "kubernetes:core/v1:Secret": ("data",),
    "gcp:secretmanager/secretVersion:SecretVersion": ("secretData",),
    "gcp:alloydb/cluster:Cluster": ("initialUser", "password"),
}


def _preview_inputs(resource):
    inputs = resource.get("inputs")
    path = _SECRET_FIELDS.get(resource["type"])
    if not path or not isinstance(inputs, dict):
        return inputs
    result = parent = inputs.copy()
    for key in path[:-1]:
        if not isinstance(parent.get(key), dict):
            return inputs
        parent[key] = parent[key].copy()
        parent = parent[key]
    value = parent.get(path[-1])
    signature = "4dabf18193072939515e22adb298388d"
    if (isinstance(value, dict) and set(value) == {signature, "ciphertext"}
            and value[signature] == "1b47061264138c4ac30d75fd1eb44270"
            and isinstance(value["ciphertext"], str) and value["ciphertext"]):
        parent[path[-1]] = "[secret]"
    return result


def _check_refresh(module, steps, summary, checkpoint):
    # Pulumi can emit per-resource refresh steps even when the summary
    # contains only "same". Bind these reads to the completed update.
    if not summary or set(summary) - {"same", "read"}:
        raise ValueError("unexpected changes during confirmation")
    resources = {item["urn"]: item for item in checkpoint}
    if len(resources) != len(checkpoint):
        raise ValueError("duplicate checkpoint resource")
    seen = set()
    for step in steps:
        if step["op"] != "refresh":
            continue
        urn = step["urn"]
        old, new = step.get("oldState"), step.get("newState")
        if urn in seen or urn not in resources or not old or not new:
            raise ValueError("unconfirmed refresh resource")
        seen.add(urn)
        expected = resources[urn]
        states = (expected, old, new)
        if any(s.get("external") for s in states):
            _check_reference(module, urn, states)
        if (not expected.get("id") and expected["type"] != "pulumi:pulumi:Stack"
                or old.get("id") != expected.get("id") or new.get("id") != expected.get("id")
                or expected.get("delete")
                or expected["type"].startswith(("gcp:", "kubernetes:")) and (
                    not expected.get("inputs") or old.get("inputs") != _preview_inputs(expected)
                    or step.get("detailedDiff"))
                or old.get("inputs") != new.get("inputs") or old.get("delete") or new.get("delete")):
            raise ValueError("refresh identity or inputs changed")
    if any(item["type"].startswith(("gcp:", "kubernetes:")) and urn not in seen
           for urn, item in resources.items()):
        raise ValueError("incomplete cloud refresh")


def execute(env, module, action, *, approved=None, check=None, request_id=None, refresh=False,
            checkpoint=None):
    if checkpoint is not None and (action != "preview" or not refresh or check or approved is not None):
        raise ValueError("checkpoints may only confirm a read-only preview")
    # Saved plans contain provider inputs. Never place one in the release log.
    with tempfile.TemporaryDirectory(prefix="cp-infra-") as directory:
        plan = str(Path(directory) / "preview")
        preview = json.loads(cli(env, module, [
            "preview", "--json", "--diff", *(["--refresh"] if refresh else []), "--save-plan", plan
        ]))
        steps = preview.get("steps", [])
        safe = {"same", "create", "update", "read"}
        if refresh and check and module in {"gke", "observability"} and (isolation.personal() or isolation.managed()):
            safe.add("refresh")
        summary = preview.get("changeSummary", {})
        if env == isolation.ENV and checkpoint is not None and any(s["op"] == "refresh" for s in steps):
            _check_refresh(module, steps, summary, checkpoint)
            safe.add("refresh")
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
        if check:
            check(steps)
        # A URN alone does not bind a change. In particular, the node limit
        # could drift without affecting the resource list or summary.
        changes = sorted((s for s in steps if s["op"] not in {"same", "read"}),
                         key=lambda step: step["urn"])
        details = [[s["urn"], s["op"], (s.get("oldState") or {}).get("id"),
                    (s.get("oldState") or {}).get("inputs"),
                    (s.get("newState") or {}).get("inputs"), s.get("detailedDiff")]
                   for s in changes]
        result = {"stack": scope(env, module), "changes": summary, "change_digest": digest(details),
                  "resources": sorted([s["op"], s["urn"]] for s in steps if s["op"] != "same")}
        if approved is not None and approved != result:
            raise ValueError("Pulumi preview changed since approval")
        if action == "apply":
            command = ["up", "--yes", "--skip-preview", "--plan", plan]
            if refresh:
                command.append("--refresh")
            if request_id:
                command.extend(["--message", f"cpctrl/{request_id}"])
            try:
                cli(env, module, command)
                result["outputs"] = read(env, module)
            except (ValueError, KeyError, OSError, subprocess.SubprocessError) as exc:
                if not request_id:
                    raise
                raise UnconfirmedApply("inspect the original Pulumi operation") from exc
        return result


def prerequisites(module):
    upstream = set(DEPENDENCIES[module])
    for dep in DEPENDENCIES[module]:
        upstream.update(prerequisites(dep))
    return upstream


def bootstrap_catalog(request):
    """Read-only phase for stacks that cannot yet run a resource preview."""
    env, target = request["environment"], request["component"]
    if env != isolation.ENV or not request.get("release_id") or request["options"].get("bootstrap") is not True:
        raise ValueError("explicit bootstrap required")
    if target == "all":
        selected = {m for stage, m in discover() if stage == env}
    else:
        scope(env, target)
        selected = {target} | prerequisites(target)
    if not selected:
        raise ValueError("unexpected bootstrap scope")
    missing, existing = [], {}
    for key in sorted(selected):
        name = scope(env, key)
        rows = json.loads(cli(env, key, ["stack", "ls", "--json",
            "--fully-qualify-stack-names", "--organization", os.environ["CP_PULUMI_ORG"]]))
        if not isinstance(rows, list) or any(not isinstance(row.get("name"), str) for row in rows):
            raise ValueError("invalid stack catalog")
        if name not in {item["name"] for item in rows}:
            missing.append(key)
        else:
            data = json.loads(cli(env, key, ["stack", "output", "--json"]))
            existing[key] = digest(validate(env, key, data)) if data != {} else None
    return dict(environment=env, component=target, release_id=request["release_id"],
                sha256=request["sha256"], selected=sorted(selected), organization=os.environ["CP_PULUMI_ORG"],
                missing=missing, existing=existing)


def preview(request):
    """Plan a single authorized phase without initializing stacks."""
    if request["action"] != "preview":
        raise ValueError("expected preview")
    if request.get("options", {}).get("bootstrap") is True:
        catalog = bootstrap_catalog(request)
        if catalog["missing"]:
            return dict(catalog, status="initialize-only")
        target = request["component"]
        if any(value is None and key != target for key, value in catalog["existing"].items()):
            raise ValueError("preview uninitialized prerequisites individually first")
    return run(request, {}, {})


def confirm(env, module, request_id):
    """Recover only from a matching backend receipt and live readback."""
    history = json.loads(cli(env, module, ["stack", "history", "--json", "--page-size", "1"]))
    if (not history or history[0].get("message") != f"cpctrl/{request_id}"
            or history[0].get("kind") != "update" or history[0].get("result") != "succeeded"):
        return None
    deployment = json.loads(cli(env, module, ["stack", "export"]))["deployment"]
    if not deployment.get("resources") or deployment.get("pending_operations"):
        return None
    live = execute(env, module, "preview", refresh=True, checkpoint=deployment["resources"])
    if set(live["changes"]) - {"same", "read"} or any(
            op not in {"read", "refresh"} for op, _ in live["resources"]):
        return None
    return read(env, module)


def reconcile(request, approved):
    """Inspect a lost receipt. Never rerun stack init or up."""
    env, module = request["environment"], request["component"]
    if (request["action"] != "apply" or approved.get("environment") != env
            or approved.get("component") != module or approved.get("sha256") != request["sha256"]
            or approved.get("release_id") != request["release_id"]):
        raise ValueError("unexpected infrastructure owner")
    if approved.get("status") == "initialize-only":
        actual = bootstrap_catalog(request)
        expected = dict(approved["existing"], **dict.fromkeys(approved["missing"]))
        if dict(actual, status="initialize-only") != dict(approved, missing=[], existing=expected):
            return {"status": "UNKNOWN"}
        return {"status": "VERIFIED", "initialized": approved["missing"]}
    verified = {}
    if not approved.get("completed"):
        return {"status": "UNKNOWN"}
    for key, entry in approved["completed"].items():
        if entry.get("stack") != scope(env, key):
            raise ValueError("changed stack scope")
        outputs = confirm(env, key, request["request_id"])
        if not outputs:
            return {"status": "UNKNOWN"}
        verified[key] = digest(outputs)
    return {"status": "VERIFIED", "outputs_digest": verified}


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
    approved = request.get("approved_preview")
    if "approved_preview" in request:
        if action != "apply" or not isinstance(approved, dict):
            raise ValueError("expected an approved apply plan")
        if approved.get("status") == "initialize-only":
            if not bootstrap or approved != dict(bootstrap_catalog(request), status="initialize-only"):
                raise ValueError("bootstrap catalog changed since approval")
            for key in approved["missing"]:
                cli(env, key, ["stack", "init", "--no-select"])
            catalog = bootstrap_catalog(request)
            if (catalog["missing"] or any(catalog["existing"][k] is not None for k in approved["missing"])
                    or any(catalog["existing"][k] != value for k, value in approved["existing"].items())):
                raise RuntimeError("stack initialization not confirmed")
            return dict(catalog, status="initialized", next="preview resources in dependency order")
        if (approved.get("status") != "succeeded" or approved.get("environment") != env
                or approved.get("sha256") != request["sha256"]
                or set(approved.get("completed", {})) != selected
                or not all(isinstance(v, dict) and v.get("change_digest")
                           for v in approved["completed"].values())
                or (env == isolation.ENV and (approved.get("component") != module
                    or approved.get("release_id") != request["release_id"]))):
            raise ValueError("approved preview does not match requested stacks")
    if bootstrap and approved is None and module != "all":
        if env != isolation.ENV:
            raise ValueError("partial bootstrap is only supported for ultra")
        selected.update(prerequisites(module))
    for target in selected:
        scope(env, target)
    for key, data in stacks.items():
        if key in DEPENDENCIES:
            validate(env, key, data)
    completed, failed, uncertain = {}, {}, []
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
        for key in previous.get("uncertain", []):
            if key not in selected or key in completed:
                raise ValueError("unexpected pending module")
            observed = confirm(env, key, request["request_id"])
            if observed is None:
                raise UnconfirmedApply("unconfirmed Pulumi operation")
            completed[key] = {"outputs": observed, "recovered": True}
    if bootstrap and approved is None:
        initialize(env, selected, module, completed)
    existing = set()
    for key in selected:
        for upstream in set(DEPENDENCIES[key]) - selected:
            read(env, upstream)
            existing.add(upstream)
    pending = selected - completed.keys()
    with ThreadPoolExecutor(max_workers=4) as executor:
        while ready := {key for key in pending if set(DEPENDENCIES[key]) <= completed.keys() | existing}:
            jobs = {}
            for key in ready:
                args = dict(approved=approved["completed"][key], request_id=request["request_id"]) if approved else {}
                jobs[executor.submit(copy_context().run, execute, env, key, action, **args)] = key
            for job in as_completed(jobs):
                key = jobs[job]
                try:
                    completed[key] = job.result()
                except UnconfirmedApply as exc:
                    uncertain.append(key)
                    failed[key] = str(exc)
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
    if uncertain:
        result["uncertain"] = sorted(uncertain)
    if failed or pending:
        raise RuntimeError(json.dumps(result, sort_keys=True))
    return result
