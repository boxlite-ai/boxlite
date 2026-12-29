"""Generation-scoped ultra lifecycle. Never import an existing Pulumi checkpoint."""
from copy import deepcopy
from threading import Lock
import json
import os
from pathlib import Path
import secrets
import subprocess
import shutil
import uuid

from infra import isolation, rehearsal, run
from release import batch, candidate, state
from release.mac_cloud import Cloud, verify_permissions
from release.rollout import write_record


def current(ctx):
    ctx.check_mount()
    record = state.read(ctx.directory / "environment.json")
    if (record["project"] != isolation.PROJECT or record["region"] != ctx.region
            or record["owner"] != ctx.actor or record["mount"] != ctx.mount
            or record["environment"] != "ultra" or not set(record["stacks"]) <= run.DEPENDENCIES.keys()):
        raise ValueError("foreign lifecycle state")
    state.identifier(record["id"])
    if isolation.managed():
        if ("rehearsal" in record or record["handoff"]["host"] != ctx.actor.removeprefix("management-")
                or record["handoff"]["network"] != run.digest(record["network"])
                or record["handoff"]["generation"] != record["id"] or record["handoff"]["stage"] != "attached"
                or record["bucket"] != os.getenv("CP_RELEASE_BUCKET") or record["bucket"].startswith("ultra-mock-")):
            raise ValueError("management binding changed")
    return record


def check_channel(record):
    if os.getenv("CP_RELEASE_BUCKET") != record["rehearsal"]["bucket"]:
        raise ValueError("rehearsal bucket changed")


def rehearsal_ticket(ctx, req, *, reserve=False):
    record = current(ctx)
    check_channel(record)
    base = ctx.directory / record["id"]
    if (record["phase"] != "ready" or set(record["stacks"]) != set(run.DEPENDENCIES)
            or any(s["phase"] != "ready" for s in record["stacks"].values())
            or req["release_id"] != record["rehearsal"]["release_id"]
            or req["component"] not in state.SERVICES - {"runner"}
            or req["action"] != "deploy" or not req["tag"].startswith("mock-")
            or (base / "initialized").exists()):
        raise ValueError("initial mock deployment requires a fresh rehearsal generation")
    candidate = dict(tag=req["tag"], sha256=req["sha256"])
    # All first installs use the same candidate. Persist before dispatch so an
    # interrupted request can resume, but a second deploy cannot bypass pause.
    for name, value in (("candidate", candidate), (req["component"], req["request_id"])):
        path = base / ("bootstrap-" + name + ".json")
        if path.exists():
            if state.read(path) != value:
                raise ValueError("bootstrap already reserved for another request or candidate")
        elif reserve:
            state.publish(path, value)


def managed_ticket(ctx, req, *, reserve=False):
    """Bind every initial service to a single native candidate and release."""
    record = current(ctx)
    base = ctx.directory / record["id"]
    bind = (req["component"], req["action"]) == ("runner", "bind")
    if (not isolation.managed() or record["phase"] != "ready" or set(record["stacks"]) != set(run.DEPENDENCIES)
            or any(s["phase"] != "ready" for s in record["stacks"].values())
            or (not bind and (req["component"] not in state.SERVICES - {"runner"} or req["action"] != "deploy"
                              or req["options"].get("bootstrap") is not True)) or req["tag"].startswith("mock-")
            or (base / "initialized").exists()):
        raise ValueError("initial service deployment requires a fresh native generation")
    pin = dict(tag=candidate.match(candidate.TAG, req["tag"]), sha256=candidate.match(candidate.HASH, req["sha256"]),
               release_id=state.identifier(req["release_id"]))
    if bind:
        previous = state.read(base / "bootstrap-candidate.json")
        if (req["options"] or pin["tag"] != previous["tag"] or pin["sha256"] != previous["sha256"]):
            raise ValueError("initial stable pointer must match the deployed candidate")
        return
    for name, value in (("candidate", pin), (req["component"], state.identifier(req["request_id"]))):
        path = base / ("bootstrap-" + name + ".json")
        if path.exists():
            if state.read(path) != value:
                raise ValueError("native bootstrap candidate or request changed")
        elif reserve:
            state.publish(path, value)


def finish_rehearsal(ctx, req):
    record = current(ctx)
    check_channel(record)
    finish_generation(ctx, req, record)


def finish_managed(ctx, req):
    if not isolation.managed():
        raise ValueError("management generation required")
    finish_generation(ctx, req, current(ctx))


def finish_generation(ctx, req, record):
    if req["options"].get("bootstrap"):
        return
    if req["action"] in ("resize", "scale") and req["component"] in state.INFRA | {"clickhouse"}:
        module = "observability" if req["component"] == "clickhouse" else req["component"]
        entry = record["stacks"][module]
        if inventory(module) != entry["inventory"]:
            raise ValueError("resource identity changed during sizing")
        entry["config"] = rehearsal.sized(module, entry["config"], req["options"])
        write_record(ctx.directory / "environment.json", record)
    write_record(ctx.directory / record["id"] / "initialized", {"release_id": req["release_id"]})


def check_backend(env, module, args):
    generation = state.identifier(os.environ["CP_LOCAL_RUN"])
    root = Path.home().resolve() / ".boxlite-cpctrl/ultra/iam" / generation / "state"
    if isolation.managed():
        root = isolation.MANAGEMENT_ROOT / "ultra" / generation / "state"
        if module == "network" or (args[:1] != ["stack"] and
                os.environ["CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"] != "ultra-infra" + isolation.DOMAIN):
            raise ValueError("network is read-only and stack changes require the infra identity")
    if (env != "ultra" or module not in run.DEPENDENCIES or root.resolve() != root
            or os.getenv("PULUMI_BACKEND_URL") != root.as_uri() or not root.is_dir()
            or os.environ.get("CP_PULUMI_ORG") != "organization"
            or not args or args[0] not in ("stack", "preview", "up", "destroy", "refresh", "config")
            or (args[0] == "config" and args != ["config", "--json"])
            or (args[0] == "stack" and args[1] not in ("init", "output", "export", "history", "ls"))
            or any(flag in args for flag in ("--target", "--replace", "--exclude-protected",
                                              "--target-dependents", "--stack", "--remove"))):
        raise ValueError("invalid local Pulumi operation or backend")


def token():
    if isolation.managed():
        from release.runner_clients import access_token
        return access_token()
    from cpctrl.workstation import ReadOnly
    return ReadOnly.token()


def bound(ctx):
    return ((isolation.personal() and isolation.writer.get() == ctx.actor)
            or (isolation.managed() and isolation.management.get() == ctx.actor))


def setup(ctx, record, fresh=False):
    from cpctrl.workstation import private
    if not bound(ctx) or run.ROOT.is_relative_to(Path.cwd()):
        raise ValueError("verified generation launcher required")
    auth = token()
    directory = ctx.directory / record["id"]
    if fresh:
        directory.mkdir(mode=0o700)
        (directory / "state").mkdir(mode=0o700)
        write_record(directory / "key.json", dict(passphrase=secrets.token_hex(32)))
    if not directory.is_dir() or not (directory / "state").is_dir():
        raise ValueError("lifecycle backend missing")
    base = private(directory)
    backend = private(base / "state")
    os.environ.update(PULUMI_BACKEND_URL=backend.as_uri(), CP_LOCAL_RUN=record["id"],
                      PULUMI_CONFIG_PASSPHRASE=state.read(base / "key.json")["passphrase"],
                      PULUMI_SKIP_UPDATE_CHECK="true", PULUMI_DISABLE_AUTOMATIC_PLUGIN_ACQUISITION="true",
                      GOOGLE_OAUTH_ACCESS_TOKEN=auth)
    if isolation.managed():
        os.environ["CP_BOUND_NETWORK"] = json.dumps(record["outputs"])
        run.managed_network("ultra")
    for module, entry in record["stacks"].items():
        if "config" in entry:
            (run.ROOT / module / "Pulumi.ultra.yaml").write_text(entry["config"])
    return Cloud(auth)


def authorize(ctx, component):
    record = current(ctx)
    if (not bound(ctx) or "delegated" in record or record["id"] != os.getenv("CP_LOCAL_RUN") or record["phase"] != "ready"):
        raise ValueError("environment changed")
    key = "observability" if component == "clickhouse" else component
    modules = [key] if key in run.DEPENDENCIES else []
    if not modules and "gke" not in record["stacks"]:
        raise ValueError("service operations require this generation's GKE cluster")
    if modules and key not in record["stacks"]:
        raise ValueError("component outside this generation")
    if isolation.managed():
        expected = "ultra-infra" if modules else "ultra-release"
        if os.environ["CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"] != expected + isolation.DOMAIN:
            raise ValueError("unexpected active management identity")
    verify_permissions(os.environ["GOOGLE_OAUTH_ACCESS_TOKEN"], modules)


def connect(ctx):
    record = current(ctx)
    if record["phase"] != "ready" or "delegated" in record:
        raise ValueError("complete the environment operation first")
    cloud = setup(ctx, record)
    cloud.check_network(record["id"], record["network"])
    # Never execute kubectl against the user's existing kubeconfig, even if
    # a context with the expected name already exists on the laptop.
    managed = isolation.managed()
    # management.session creates a private temporary directory per invocation.
    config = (Path(os.environ["CLOUDSDK_CONFIG"]) if managed else run.ROOT) / "ultra.json"
    os.environ["KUBECONFIG"] = str(config)
    if "gke" in record["stacks"]:
        gke = run.read("ultra", "gke")
        name = "gke_{project}_{region}_{cluster}".format(**gke)
        from ipaddress import ip_address
        endpoint = ip_address(gke["endpoint"])
        if not endpoint.is_private or not gke["certificate"]:
            raise ValueError("expected a private GKE endpoint")
        certificate = gke["certificate"]
        if certificate == "[secret]":
            # Pulumi propagates secrecy from masterAuth to the public CA.
            # Resolve this single output, never the rest of the stack secrets.
            import base64
            certificate = json.loads(cli("gke", "stack", "output", "certificate", "--json", "--show-secrets"))
            if not base64.b64decode(certificate, validate=True).startswith(b"-----BEGIN CERTIFICATE-----"):
                raise ValueError("invalid cluster CA")
        plugin_env = []
        if isolation.managed():
            key = "CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"
            plugin_env.append({"name": key, "value": os.environ[key]})
        config.write_text(json.dumps({
            "apiVersion": "v1", "kind": "Config", "current-context": name,
            "clusters": [{"name": name, "cluster": {"server": f"https://{endpoint}",
                          "certificate-authority-data": certificate, **isolation.private_proxy()}}],
            "contexts": [{"name": name, "context": {"cluster": name, "user": name}}],
            "users": [{"name": name, "user": {"exec": {
                "apiVersion": "client.authentication.k8s.io/v1beta1",
                "command": "gke-gcloud-auth-plugin", "env": plugin_env}}}],
        }))
    def check_owner(module):
        if inventory(module) != record["stacks"][module]["inventory"]:
            raise ValueError("stack ownership changed")

    run.stack_reads(record["stacks"], check_owner)


def cli(module, *args):
    return run.cli("ultra", module, list(args))


def inventory(module):
    if module == "network" and isolation.managed():
        # Managed VM consumes verified outputs, never the network checkpoint.
        return {}
    deployment = json.loads(cli(module, "stack", "export"))["deployment"]
    if not deployment.get("manifest") or deployment.get("pending_operations"):
        raise ValueError("unresolved provider operations")
    found = {}
    for resource in deployment.get("resources", []):
        urn, kind = resource["urn"], resource["type"]
        if (not urn.startswith(f"urn:pulumi:ultra::cp-{module}::") or resource.get("protect")
                or resource.get("delete") or resource.get("retainOnDelete") or urn in found):
            raise ValueError("unowned, protected or pending resource")
        isolation.check_step(dict(urn=urn, newState=resource))
        if kind != urn.split("::")[2].split("$")[-1]:
            raise ValueError("resource type mismatch")
        if kind in ("pulumi:pulumi:Stack", "pulumi:pulumi:StackReference"):
            continue
        if not resource.get("id") or resource.get("external"):
            raise ValueError("unverified resource ID")
        outputs = resource.get("outputs", {})
        # Provider IDs can be reusable names. Bind immutable IDs where exposed.
        found[urn] = [resource["id"], outputs.get("uid"), outputs.get("creationTimestamp"),
                      outputs.get("createTime"), (outputs.get("metadata") or {}).get("uid")
                      if kind.startswith("kubernetes:") else None]
    return found


def check_create(steps):
    if not steps or not any(s["urn"].split("::")[2].startswith("gcp:") for s in steps):
        raise ValueError("empty resource plan")
    for step in steps:
        kind = step["urn"].split("::")[2]
        if step["op"] == "read" and kind == "pulumi:pulumi:StackReference":
            continue
        if (step["op"] != "create" or step.get("oldState") or step["newState"].get("protect")
                or step["newState"].get("retainOnDelete")):
            raise ValueError("only fresh unprotected resources may be created")


def destroy_preview(module, expected):
    if inventory(module) != expected:
        raise ValueError("resource inventory changed")
    cli(module, "refresh", "--preview-only", "--expect-no-changes")
    preview = json.loads(cli(module, "destroy", "--preview-only", "--json"))
    seen = set()
    for step in preview["steps"]:
        urn = step["urn"]
        if not urn.startswith(f"urn:pulumi:ultra::cp-{module}::"):
            raise ValueError("foreign stack deletion")
        kind = urn.split("::")[2]
        if kind in ("pulumi:pulumi:Stack", "pulumi:pulumi:StackReference"):
            continue
        if (step["op"] != "delete" or urn not in expected or urn in seen
                or step["oldState"]["id"] != expected[urn][0]):
            raise ValueError("unverified deletion")
        seen.add(urn)
    required = {urn for urn in expected if not urn.split("::")[2].startswith("pulumi:providers:")}
    if not expected or not required <= seen or inventory(module) != expected:
        raise ValueError("incomplete destruction preview")


def reconcile(module, entry):
    # Never repeat an interrupted provider call based on local intent alone.
    history = json.loads(cli(module, "stack", "history", "--json", "--page-size", "1"))
    if (not history or history[0].get("message") != "cpctrl/" + entry["request"]
            or history[0]["kind"] != entry["operation"] or history[0]["result"] not in ("succeeded", "failed")):
        raise ValueError("unknown Pulumi outcome, inspect original operation")
    found = inventory(module)
    if entry["operation"] == "destroy" and any(
            entry["inventory"].get(k) != v for k, v in found.items()):
        raise ValueError("unexpected remaining resources")
    if "rbac_additions" in entry:
        entry["recovery_additions"] = entry.pop("rbac_additions")
    if "recovery_additions" in entry:
        expected = entry["inventory"]
        allowed = expected.keys() | set(entry["recovery_additions"])
        if (not found.keys() <= allowed or any(found.get(k) != v for k, v in expected.items())
                or (history[0]["result"] == "succeeded" and found.keys() != allowed)):
            raise ValueError("GKE recovery changed existing resources")
        del entry["recovery_additions"]
    entry["inventory"] = found
    if history[0]["result"] == "failed":
        entry["phase"] = "partial" if found else "empty"
    elif entry["operation"] == "destroy":
        if found:
            raise ValueError("incomplete removal")
        entry["phase"] = "empty"
    else:
        if not found:
            raise ValueError("missing provisioned resources")
        run.read("ultra", module)
        entry["phase"] = "ready"


def recover_failed_stack(record):
    """Reopen only an empty, explicitly retired failed creation. Never apply here."""
    stacks = record["stacks"]
    if (record["phase"] != "destroying" or len(stacks) != 2
            or stacks.get("network", {}).get("phase") != "ready"):
        raise ValueError("expected one retired stack and its retained network")
    module, = stacks.keys() - {"network"}
    entry = stacks[module]
    if entry["phase"] != "empty" or entry["inventory"] or inventory(module):
        raise ValueError("retired stack is not empty")
    history = json.loads(cli(module, "stack", "history", "--json", "--page-size", "2"))
    if (len(history) != 2 or history[0]["message"] != "cpctrl/" + entry["request"]
            or history[0]["kind"] != "destroy" or history[0]["result"] != "succeeded"
            or history[1]["kind"] != "update" or history[1]["result"] != "failed"
            or not history[1]["message"].startswith("cpctrl/")):
        raise ValueError("no verified cleanup of failed creation")
    state.identifier(history[1]["message"].removeprefix("cpctrl/"))
    stacks[module] = dict(config=entry["config"], phase="initialized", inventory={})
    record["phase"] = "creating"


TELEMETRY_REPAIRS = {
    "kubernetes:networking.k8s.io/v1:NetworkPolicy::telemetry": "clickhouse",
    "kubernetes:core/v1:Secret::credentials": "cp-clickhouse",
    "kubernetes:core/v1:PersistentVolume::telemetry": "ultra-telemetry",
    "kubernetes:core/v1:PersistentVolumeClaim::telemetry": "telemetry",
    "kubernetes:core/v1:Service::otel": "otel-collector-internal",
    "kubernetes:apps/v1:StatefulSet::clickhouse": "clickhouse",
    "gcp:dns/recordSet:RecordSet::otel": None,
    "gcp:compute/diskResourcePolicyAttachment:DiskResourcePolicyAttachment::telemetry": None,
}


def check_rbac_recovery(steps, expected):
    return check_recovery("gke", steps, expected)


def check_recovery(module, steps, expected):
    group = "rbac.authorization.k8s.io"
    name = "autoscaler-next"
    role = dict(apiGroup=group, kind="Role", name=name)
    grants = dict(Role=dict(rules=[
        dict(apiGroups=["coordination.k8s.io"], resources=["leases"], resourceNames=[name], verbs=["get", "update"]),
        dict(apiGroups=[""], resources=["pods"], verbs=["list"])]),
        RoleBinding=dict(roleRef=role, subjects=[dict(kind="ServiceAccount", name=name, namespace="ultra")]))
    seen, added = set(), set()
    for step in steps:
        urn, op = step["urn"], step["op"]
        kind = urn.split("::")[2]
        if op == "refresh":
            before, after = step["oldState"], step["newState"]
            if before.get("id") != after.get("id") or step.get("detailedDiff"):
                raise ValueError("resource changed during refresh")
            if kind not in ("pulumi:pulumi:Stack", "pulumi:pulumi:StackReference"):
                if urn not in expected or expected[urn][0] != after.get("id") or urn in seen:
                    raise ValueError("unexpected live resource")
                seen.add(urn)
        elif op == "same" or (op == "read" and kind == "pulumi:pulumi:StackReference"):
            continue
        elif op == "create" and not step.get("oldState") and urn not in expected and urn not in added:
            values = step["newState"]["inputs"]
            if module == "observability":
                key = urn.removeprefix("urn:pulumi:ultra::cp-observability::")
                if (key == urn or key not in TELEMETRY_REPAIRS
                        or values.get("metadata", {}).get("name") != TELEMETRY_REPAIRS[key]
                        or step["newState"].get("protect") or step["newState"].get("retainOnDelete")):
                    raise ValueError("unapproved telemetry resource")
                if kind.endswith(":StatefulSet"):
                    spec = values["spec"]
                    if (spec["replicas"] != 1 or len(spec["template"]["spec"]["containers"]) != 1
                            or spec["template"]["spec"]["containers"][0]["image"] != os.environ["CP_CLICKHOUSE_IMAGE"]):
                        raise ValueError("unexpected telemetry workload")
                added.add(urn)
                continue
            obj = values["kind"]
            if (obj not in grants or urn != f"urn:pulumi:ultra::cp-gke::kubernetes:{group}/v1:{obj}::scaler"
                    or values["metadata"]["name"] != name or values["metadata"]["namespace"] != "ultra"
                    or any(values.get(k) != v for k, v in grants[obj].items())
                    or step["newState"].get("protect") or step["newState"].get("retainOnDelete")):
                raise ValueError("unapproved RBAC grant")
            added.add(urn)
        else:
            raise ValueError("recovery cannot mutate existing resources")
    # Pulumi omits its built-in StackReference provider from refresh steps.
    # Its ID is still checked by the full stack exports before and after apply.
    prefix = f"urn:pulumi:ultra::cp-{module}::pulumi:providers:"
    omitted = set(expected) - seen - {prefix + "pulumi::default"}
    if module == "observability":
        # The default random provider has no cloud-side object to refresh.
        omitted = {u for u in omitted if not u.startswith(prefix + "random::default_")}
    if omitted or not seen or not added:
        raise ValueError("incomplete recovery preview")
    return added


def manage(ctx, verb, modules=None, *, keep_network=False, complete_rbac=False, complete_telemetry=False,
           rehearsal_release=None, workers=4):
    if (complete_rbac or complete_telemetry) and (verb != "recover" or complete_rbac == complete_telemetry):
        raise ValueError("expected one recovery target")
    if keep_network and verb != "destroy":
        raise ValueError("network retention only applies to destruction")
    with state.locked(ctx.directory) as fence:
        if not bound(ctx) or (ctx.directory / "active.json").exists():
            raise ValueError("release in progress or missing identity")
        ctx.check_mount()
        path = ctx.directory / "environment.json"
        record = current(ctx) if path.exists() else None
        managed = isolation.managed()
        if managed and (not record or rehearsal_release or "network" in (modules or ())
                        or verb == "preview" or verb == "destroy" and not keep_network):
            raise ValueError("import the private network first and retain it during managed teardown")
        if record and "delegated" in record:
            if verb == "status":
                return dict(status="VERIFIED", phase="delegated")
            raise ValueError("network in use by management VM")
        if verb == "status":
            phase = record["phase"] if record else "absent"
            if phase == "absent":
                if Cloud(token()).inventory():
                    raise ValueError("unowned ultra network resources")
            elif phase == "ready":
                connect(ctx)
            return dict(status="VERIFIED" if phase in ("ready", "absent") else "UNKNOWN",
                        phase=phase, modules={m: e["phase"] for m, e in record["stacks"].items()} if record else {})
        if verb not in ("create", "destroy", "preview", "recover") or (verb == "recover" and not record):
            raise ValueError("unsupported environment operation")
        fresh = not record or record["phase"] == "absent"
        if verb == "destroy" and not fresh and "rehearsal" in record:
            deliveries = ctx.directory / record["id"] / "deliveries"
            from release.delivery import rejected
            if deliveries.exists() and any((p / "claimed").exists() and not (p / "removed").exists()
                                           and not rejected(p) for p in deliveries.iterdir()):
                raise ValueError("reconcile all mock deliveries before destroying their infrastructure")
        if rehearsal_release is not None:
            from release.candidate import MOCK_BUCKET, match
            if verb != "create":
                raise ValueError("rehearsal must be selected at creation")
            ticket = dict(release_id=state.identifier(rehearsal_release),
                          bucket=match(MOCK_BUCKET, os.getenv("CP_RELEASE_BUCKET", "")))
            if fresh and (ctx.directory / rehearsal_release).exists():
                raise ValueError("use a fresh rehearsal release ID")
            if not fresh and record.get("rehearsal") != ticket:
                raise ValueError("cannot change an existing generation")
        if verb == "recover" and fresh:
            raise ValueError("no retained environment")
        if verb == "destroy" and fresh:
            if Cloud(token()).inventory():
                raise ValueError("no local proof of ownership")
            return dict(status="VERIFIED", phase="absent", changed=[])
        if fresh:
            record = dict(id=str(uuid.uuid4()), environment="ultra", project=isolation.PROJECT,
                          region=ctx.region, owner=ctx.actor, mount=ctx.mount, stacks={}, phase="creating")
            if rehearsal_release is not None:
                record["rehearsal"] = ticket
        if verb == "create" and "rehearsal" in record:
            check_channel(record)
        if verb == "preview":
            if not fresh:
                raise ValueError("fresh network preview requires an absent environment")
            Cloud(token()).ready({"network"}, True, preview=True)
            setup(ctx, record, fresh=True)
            try:
                cli("network", "stack", "init", "--no-select")
                result = run.execute("ultra", "network", "preview", check=check_create)
                return dict(status="PLANNED", executable=False, **result)
            finally:
                shutil.rmtree(ctx.directory / record["id"])
        stacks = record["stacks"]
        selected = set(stacks)
        if verb == "create":
            if record["phase"] == "destroying":
                raise ValueError("finish previous destruction first")
            requested = set(modules or [k for env, k in run.discover() if env == "ultra"])
            for key in requested:
                selected.update({key} | run.prerequisites(key))
            # No backend or ticket is created if IAM or a prerequisite is missing.
            pending = {key for key in selected if key not in stacks
                       or stacks[key]["phase"] in ("initializing", "initialized")}
            if pending.intersection({"gke", "observability"}):
                isolation.private_proxy()
            if pending:
                Cloud(token()).ready(pending, fresh)
        cloud = setup(ctx, record, fresh)

        def save(snapshot=record):
            fence()
            ctx.check_mount()
            write_record(path, snapshot)

        # A worker owns its detached entry. Never serialize another worker's
        # uncommitted edits together with a durable intent.
        mutex = Lock()

        def commit(module, entry):
            with mutex:
                updated = deepcopy(entry)
                save(dict(record, stacks={**stacks, module: updated}))
                stacks[module] = updated

        def observe(module, entry):
            reconcile(module, entry)
            if module == "network":
                if entry["phase"] == "ready":
                    record["network"] = cloud.check_network(record["id"], record.get("network"))
                elif entry["phase"] == "partial":
                    live = cloud.inventory()
                    if (live and live.get("vpc", [None, None])[1] != "cpctrl/" + record["id"]
                            or any(record.get("network", live).get(k) != v for k, v in live.items())):
                        raise ValueError("partial network does not belong to this run")
                    record["network"] = live
            commit(module, entry)

        for key, entry in stacks.items():
            if entry["phase"] == "pending":
                observe(key, entry)
            if entry["phase"] == "initializing":
                rows = json.loads(cli(key, "stack", "ls", "--json", "--fully-qualify-stack-names"))
                if run.scope("ultra", key) not in {row["name"] for row in rows}:
                    cli(key, "stack", "init", "--no-select")
                if inventory(key):
                    raise ValueError("unexpected nonempty stack")
                config = run.ROOT / key / "Pulumi.ultra.yaml"
                if "rehearsal" in record and "config" not in entry:
                    raise ValueError("missing original rehearsal configuration")
                entry.update(phase="initialized", config=config.read_text())
                save()
            if entry["phase"] in ("ready", "partial") and inventory(key) != entry["inventory"]:
                raise ValueError("unexpected stack drift")
        if stacks.get("network", {}).get("phase") == "ready":
            cloud.check_network(record["id"], record["network"])
        if (stacks.get("network", {}).get("phase") == "partial"
                and cloud.inventory() != record["network"]):
            raise ValueError("partial network identity changed")
        changed = []
        if complete_rbac or complete_telemetry:
            module = "gke" if complete_rbac else "observability"
            entry = stacks.get(module, {})
            upstream = run.prerequisites(module)
            if (record["phase"] != "creating" or any(v["phase"] != "ready" for k, v in stacks.items() if k != module)
                    or any(module in run.prerequisites(k) for k in stacks)
                    or not upstream <= stacks.keys()
                    or any(stacks[m]["phase"] != "ready" for m in upstream)
                    or entry.get("phase") != "partial" or entry.get("operation") != "update"):
                raise ValueError("expected a confirmed failed module creation")
            cloud.ready({module}, False)
            expected = entry["inventory"]
            request = str(uuid.uuid4())
            additions = set()

            def approve_missing(steps):
                additions.update(check_recovery(module, steps, expected))
                if inventory(module) != expected:
                    raise ValueError("stack ownership changed")
                entry.update(phase="pending", request=request, recovery_additions=sorted(additions))
                save()

            try:
                run.execute("ultra", module, "apply", check=approve_missing, request_id=request, refresh=True)
            except run.UnconfirmedApply:
                return dict(status="UNKNOWN", module=module, changed=[])
            observe(module, entry)
            found = entry["inventory"]
            if (entry["phase"] != "ready" or found.keys() != expected.keys() | additions
                    or any(found[k] != v for k, v in expected.items())):
                raise ValueError("unexpected module recovery outcome")
            record["phase"] = "ready"
            save()
            changed.append(module)
        elif verb == "recover":
            recover_failed_stack(record)
            save()
        else:
            destroying = verb == "destroy"
            if destroying:
                if keep_network and stacks.get("network", {}).get("phase") != "ready":
                    raise ValueError("cannot retain an incomplete network")
                if keep_network:
                    selected.remove("network")
                if managed:
                    cloud.require_no_runner_vms()
                if selected:
                    verify_permissions(cloud.token, selected, cleanup=True)
            elif any(s["phase"] not in ("initialized", "ready") for s in stacks.values()):
                raise ValueError("interrupted update requires reconciliation and cleanup")
            graph = batch.dependencies(run.DEPENDENCIES, selected, reverse=destroying)
            record["phase"] = "destroying" if destroying else "creating"
            save()
            initial = deepcopy(stacks)

            def worker(module):
                entry = initial.get(module, {})
                try:
                    if destroying:
                        if entry["phase"] == "empty":
                            return dict(status="VERIFIED", changed=False)
                        if entry["phase"] == "initialized":
                            if inventory(module):
                                raise ValueError("unexpected resources before first apply")
                            entry["phase"] = "empty"
                            commit(module, entry)
                            return dict(status="VERIFIED", changed=False)
                        destroy_preview(module, entry["inventory"])
                        if module == "network" and cloud.inventory() != record["network"]:
                            raise ValueError("network changed during deletion preview")
                        entry.update(phase="pending", operation="destroy", request=str(uuid.uuid4()))
                        commit(module, entry)
                        cli(module, "destroy", "--yes", "--skip-preview", "--message", "cpctrl/" + entry["request"])
                    else:
                        if entry.get("phase") == "ready":
                            return dict(status="VERIFIED", changed=False)
                        for dep in run.DEPENDENCIES[module]:
                            run.read("ultra", dep)
                        if not entry:
                            config = run.ROOT / module / "Pulumi.ultra.yaml"
                            if "rehearsal" in record:
                                config.write_text(rehearsal.initial(module, config.read_text()))
                            elif managed and module == "gke" and os.getenv("CP_NATIVE_DISPATCH_PORT"):
                                port = int(os.environ["CP_NATIVE_DISPATCH_PORT"])
                                if not 1024 <= port <= 65535 or port in (8080, 8443):
                                    raise ValueError("invalid native dispatch port")
                                settings = {"nativeDispatchPort": port}
                                if os.getenv("CP_RUNNER_ISSUER") == "1":
                                    settings["runnerIssuer"] = True
                                config.write_text(rehearsal._render(config.read_text(), settings))
                            entry.update(phase="initializing", inventory={}, config=config.read_text())
                            commit(module, entry)
                            cli(module, "stack", "init", "--no-select")
                            if inventory(module):
                                raise ValueError("unexpected nonempty stack")
                            entry.update(phase="initialized", config=config.read_text())
                            commit(module, entry)
                        request_id = str(uuid.uuid4())

                        def intent(steps):
                            check_create(steps)
                            if module == "network" and cloud.inventory():
                                raise ValueError("network collision during preview")
                            entry.update(phase="pending", operation="update", request=request_id)
                            commit(module, entry)

                        run.execute("ultra", module, "apply", check=intent, request_id=request_id)
                    observe(module, entry)
                except (ValueError, RuntimeError, OSError, LookupError, subprocess.SubprocessError) as error:
                    with mutex:
                        pending = stacks.get(module, {}).get("phase") == "pending"
                    return dict(status="UNKNOWN" if pending else "BLOCKED", error=type(error).__name__)
                complete = entry["phase"] == ("empty" if destroying else "ready")
                return dict(status="VERIFIED" if complete else "FAILED", changed=complete)

            results = batch.run(graph, worker, workers)
            result = batch.summary(results)
            result.update(modules=results, changed=[m for m, r in results.items() if r.get("changed")])
            if result["status"] != "VERIFIED":
                return dict(result, phase=record["phase"])
            if keep_network:
                cloud.check_network(record["id"], record["network"])
                if managed:
                    cloud.require_no_runner_vms()
                    result["handoff"] = dict(record["handoff"], stage="retained")
                return dict(result, phase="destroying", retained=["network"])
            if destroying and cloud.inventory():
                raise ValueError("residual network resources")
            record["phase"] = "absent" if destroying else "ready"
            save()
            return dict(result, phase=record["phase"])
        return dict(status="VERIFIED", phase=record["phase"], changed=changed)
