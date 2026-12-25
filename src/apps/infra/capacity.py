"""A sizing request narrows a reviewed stack change. It never edits stack YAML."""
import json
import re

from infra import run

# Only these inputs on the named Pulumi resources may be changed. Never
# authorize an unrelated update just because it targets the same stack.
NODE = "gcp:container/nodePool:NodePool::nodes"
PRIMARY = "gcp:alloydb/instance:Instance::primary"
READER = "gcp:alloydb/instance:Instance::read"
CACHE = "gcp:memorystore/instance:Instance::valkey"
DISK = "gcp:compute/disk:Disk::telemetry"
PV = "kubernetes:core/v1:PersistentVolume::telemetry"
PVC = "kubernetes:core/v1:PersistentVolumeClaim::telemetry"
DB = "kubernetes:apps/v1:StatefulSet::clickhouse"
REQUESTS = "spec.template.spec.containers.0.resources.requests."
FIELDS = {
    "node_limit": ("nodeLimit", {NODE: "autoscaling.totalMaxNodeCount"}),
    "machine_type": ("machineType", {NODE: "nodeConfig.machineType"}),
    "cpus": ("cpus", {PRIMARY: "machineConfig.cpuCount", READER: "machineConfig.cpuCount"}),
    "read_nodes": ("readNodes", {READER: "readPoolConfig.nodeCount"}),
    "shards": ("shards", {CACHE: "shardCount"}),
    "replicas": ("replicas", {CACHE: "replicaCount"}),
    "storage_gib": ("storageGiB", {DISK: "size", PV: "spec.capacity.storage",
                                  PVC: "spec.resources.requests.storage"}),
    "cpu": ("cpu", {DB: REQUESTS + "cpu"}),
    "memory": ("memory", {DB: REQUESTS + "memory"}),
}
OPTIONS = {
    ("gke", "resize"): ({"node_limit"}, {"machine_type"}),
    ("alloydb", "resize"): ({"cpus"},),
    ("alloydb", "scale"): ({"read_nodes"},),
    ("valkey", "scale"): ({"shards"}, {"replicas"}),
    ("observability", "resize"): ({"storage_gib"}, {"cpu", "memory"}),
}


def validate(module, action, options):
    if set(options) not in OPTIONS.get((module, action), ()):
        raise ValueError("expected a single sizing change")
    for key, value in options.items():
        forms = {"machine_type": r"[a-z][a-z0-9-]{2,60}", "cpu": r"[1-9][0-9]*m?",
                 "memory": r"[1-9][0-9]*(?:Mi|Gi)"}
        if key in forms:
            if not isinstance(value, str) or not re.fullmatch(forms[key], value):
                raise ValueError("invalid sizing parameter")
        elif type(value) is not int or value < (2 if key in {"node_limit", "cpus"} else 1):
            raise ValueError("invalid sizing integer")
    if options.get("replicas", 1) > 5 or options.get("read_nodes", 1) > 20:
        raise ValueError("unsupported replica count")


def changes(old, new, prefix=""):
    if isinstance(old, dict) and isinstance(new, dict):
        for key in old.keys() | new.keys():
            yield from changes(old.get(key), new.get(key), prefix + key + ".")
    elif isinstance(old, list) and isinstance(new, list) and len(old) == len(new):
        for index, (left, right) in enumerate(zip(old, new)):
            yield from changes(left, right, f"{prefix}{index}.")
    elif old != new or type(old) != type(new):
        yield prefix.rstrip("."), old, new


def check_scope(steps, options):
    touched = set()
    fields = {(name, path): key for key in options for name, path in FIELDS[key][1].items()}
    for step in steps:
        if step["op"] in {"read", "same"}:
            continue
        if step["op"] != "update":
            raise ValueError("sizing an existing resource cannot initialize or replace it")
        name = step["urn"].split("::", 2)[2]
        old = (step.get("oldState") or {}).get("inputs")
        new = (step.get("newState") or {}).get("inputs")
        if not old or not new or old == new:
            raise ValueError("missing resource sizing evidence")
        for path, before, after in changes(old, new):
            key = fields.get((name, path))
            if not key:
                raise ValueError("unexpected change outside sizing request")
            expected = options[key]
            if name in (PV, PVC):
                expected = f"{expected}Gi"
            if after != expected or type(expected) != type(after):
                raise ValueError("requested sizing differs from Pulumi inputs")
            if name == DISK and after <= before:
                raise ValueError("cannot shrink telemetry disk")
            touched.add(key)
    if not touched or (set(options) - touched) - {"cpu", "memory"}:
        raise ValueError("no matching sizing change in Pulumi preview")


def plan(env, module, action, options, *, approved=None, request_id=None):
    validate(module, action, options)
    for dep in sorted(run.prerequisites(module)):
        run.read(env, dep)
    config = json.loads(run.cli(env, module, ["config", "--json"]))
    for key, value in options.items():
        entry = config.get("cp:" + FIELDS[key][0], {})
        if entry.get("secret") or entry.get("value") != str(value):
            raise ValueError("CONFIG_CHANGE_REQUIRED")
    return run.execute(env, module, "preview" if approved is None else "apply",
                       approved=approved, request_id=request_id, check=lambda steps: check_scope(steps, options))
