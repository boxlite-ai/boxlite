"""Mac command to shared engine with injected GCP HTTP and Pulumi subprocesses."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import uuid
from unittest import TestCase
from unittest.mock import patch

import test_workstation as fixture
from test_cpctrl import Pool
from infra import isolation, rehearsal, run
from release import checks, engine, lifecycle, mac_cloud


class Lifecycle(TestCase):
    invoke = fixture.Mac.invoke

    def setUp(self):
        fixture.Mac.setUp(self)
        self.path.write_text(json.dumps(fixture.mac.binding(fixture.EMAIL, fixture.TOOL, "iam")))
        os.environ["CP_OPS_ISOLATED"] = "1"
        root = self.path.parent / "programs"
        shutil.copytree(run.ROOT, root, ignore=shutil.ignore_patterns("tests", ".pulumi", "__pycache__"))
        self.enterContext(patch.object(run, "ROOT", root))
        self.enterContext(patch.object(subprocess, "run", side_effect=self.pulumi))
        self.enterContext(patch.object(run, "read", side_effect=lambda *a: dict(
            project=fixture.PROJECT, region=fixture.mac.REGION, cluster="ultra",
            endpoint="127.0.0.1", certificate="test")))
        self.enterContext(patch.object(shutil, "which", return_value="installed"))
        os.environ.update(CP_RELEASE_BUCKET="ultra-mock-test", CP_CLICKHOUSE_IMAGE="example.invalid/db@sha256:"+"a"*64,
                          CP_SYSTEM_IMAGE=f"projects/{fixture.PROJECT}/global/images/ultra-mock-linux",
                          CP_DATA_IMAGE=f"projects/{fixture.PROJECT}/global/images/ultra-mock-data")
        self.data, self.history, self.commands = {}, {}, []
        self.foreign = self.ambiguous = self.bad_preview = self.deny = self.bad_delete = False
        self.missing_permissions = set()
        self.timeout = None
        self.vpc = None
        self.writes = []
        self.volume = self.path.parent / "ultra/iam"

    def google(self, url, token, *, method="GET", **kwargs):
        if method == "POST":
            return {"permissions": [] if self.deny else [
                p for p in kwargs["body"]["permissions"] if p not in self.missing_permissions]}
        if "serviceAccounts/" in url:
            return dict(email=url.split("/")[-1])
        if "/images/" in url or "/storage/" in url:
            return dict(id="sample", status="READY")
        if url.endswith("/managedZones"):
            return dict(managedZones=[dict(name="ultra", id="dns")] if self.vpc else [])
        if "nextPageToken" in kwargs.get("fields", ""):
            return {}
        if url.endswith("/networks/ultra"):
            return dict(id="vpc", description=self.vpc) if self.vpc else None
        return dict(id="mock") if self.vpc or self.foreign else None

    def pulumi(self, command, cwd, env, **kwargs):
        module = cwd.name
        self.assertEqual(env["CP_PERSONAL_RUN"], env["CP_LOCAL_RUN"])
        self.assertTrue(env["PULUMI_BACKEND_URL"].startswith(self.volume.as_uri() + "/"))
        self.assertNotIn("ephemeral", command)
        if command[1:3] == ["stack", "ls"]:
            self.assertEqual(command[3:], ["--json", "--fully-qualify-stack-names", "--non-interactive"])
        else:
            self.assertIn("organization/cp-" + module + "/ultra", command)
        op = command[1]
        self.commands.append(op)
        kind = "gcp:compute/network:Network"
        urn = f"urn:pulumi:ultra::cp-{module}::{kind}::network"
        resource = dict(urn=urn, type=kind, inputs=dict(project=fixture.PROJECT, name="ultra"))
        output = {}
        if op == "stack":
            if command[2] == "init":
                self.assertNotIn(module, self.data)
                self.data[module] = []
                if self.timeout == "init-" + module:
                    raise subprocess.TimeoutExpired(command, 60)
            elif command[2] == "ls":
                output = [dict(name=run.scope("ultra", key)) for key in self.data]
            elif command[2] == "export":
                output = dict(deployment=dict(manifest={"version": "test"}, resources=self.data[module],
                                              pending_operations=["busy"] if self.ambiguous else []))
            elif command[2] == "history":
                output = [self.history[module]]
                if command[command.index("--page-size")+1] == "2":
                    output.append(self.previous)
            else:
                self.fail(command[2])
        elif op == "preview":
            output = dict(steps=[dict(urn=urn, op="create", newState=dict(resource, protect=self.bad_preview))],
                          changeSummary={"create": 1})
        elif op == "destroy" and "--preview-only" in command:
            output = dict(steps=[dict(urn=urn, op="delete", oldState=dict(id="other" if self.bad_delete else module))])
        elif op in ("destroy", "up"):
            self.writes.append((op, module))
            self.data[module] = [dict(resource, id=module)] if op == "up" else []
            if module == "network":
                self.vpc = "cpctrl/" + env["CP_LOCAL_RUN"] if op == "up" else None
            self.history[module] = dict(kind="update" if op == "up" else "destroy",
                                        result="succeeded", message=command[command.index("--message")+1])
            if self.timeout == op:
                raise subprocess.TimeoutExpired(command, 60)
        else:
            self.assertEqual(op, "refresh")
            self.assertIn("--expect-no-changes", command)
        return subprocess.CompletedProcess(command, 0, json.dumps(output))

    def run_env(self, verb, *args, code=0):
        actual, result = self.invoke("env", verb, "ultra", *args)
        self.assertEqual(actual, code, result)
        self.assertIsNone(isolation.writer.get())
        self.assertNotIn("GOOGLE_OAUTH_ACCESS_TOKEN", os.environ)
        return result

    def test_preview_and_creation_order_then_reverse_cleanup(self):
        self.assertFalse(self.run_env("preview")["executable"])
        self.assertFalse(self.writes)
        self.data.clear()  # disposable preview backend
        self.assertEqual(self.run_env("status")["phase"], "absent")
        order = self.run_env("create")["changed"]
        self.assertEqual(set(order), set(run.DEPENDENCIES))
        for module in order:
            for dep in run.DEPENDENCIES[module]:
                self.assertLess(order.index(dep), order.index(module))
        self.assertEqual(self.run_env("create")["changed"], [])
        self.assertEqual(self.run_env("status")["phase"], "ready")
        self.assertEqual(self.run_env("destroy")["changed"], order[::-1])
        self.assertEqual(self.run_env("destroy")["changed"], [])
        self.assertEqual(len(self.writes), 2 * len(order))

    def test_parallel_create_destroy_respect_edges_without_waiting_for_slow_database(self):
        for verb, op, first, next_job in (("create", "up", "gke", "observability"),
                                         ("destroy", "destroy", "observability", "gke")):
            together = threading.Barrier(4, timeout=5)
            released = threading.Event()

            def delayed(command, cwd, **kw):
                if command[1] == op and "--preview-only" not in command:
                    self.assertTrue(isolation.personal())
                    if cwd.name in (first, "alloydb", "valkey", "runner-infra"):
                        together.wait()
                    if cwd.name == "alloydb":
                        self.assertTrue(released.wait(5))
                    if cwd.name == next_job:
                        self.assertIn((op, first), self.writes)
                        released.set()
                return self.pulumi(command, cwd, **kw)

            with patch.object(subprocess, "run", side_effect=delayed):
                result = self.run_env(verb, "--jobs", "4")
            self.assertEqual(len(result["changed"]), 6)
            self.assertTrue(released.is_set())
            self.assertEqual(self.writes[0 if verb == "create" else -1], (op, "network"))

    def test_lost_response_blocks_only_successors_and_never_resends_or_tears_down(self):
        for verb, op, successor in (("create", "up", "observability"), ("destroy", "destroy", "network")):
            def lost(command, cwd, **kw):
                result = self.pulumi(command, cwd, **kw)
                if cwd.name == "gke" and command[1] == op and "--preview-only" not in command:
                    raise subprocess.TimeoutExpired(command, 10)
                return result

            with patch.object(subprocess, "run", side_effect=lost):
                result = self.run_env(verb, code=5)
            self.assertEqual(result["modules"][successor]["status"], "SKIPPED")
            self.assertNotIn((op, successor), self.writes)
            self.assertIn((op, "valkey"), self.writes)
            self.assertEqual(self.run_env(verb)["changed"], [successor])
            self.assertEqual(self.writes.count((op, "gke")), 1)
            if verb == "create":
                self.assertEqual({action for action, _ in self.writes}, {"up"})

    def test_failed_intent_write_cannot_leak_into_another_workers_checkpoint(self):
        persist = lifecycle.write_record

        def fail_intent(path, snapshot):
            gke = snapshot.get("stacks", {}).get("gke", {})
            if gke.get("phase") == "pending":
                raise OSError("no space")
            persist(path, snapshot)

        with patch.object(lifecycle, "write_record", side_effect=fail_intent):
            result = self.run_env("create", code=3)
        self.assertEqual(result["modules"]["gke"]["status"], "BLOCKED")
        self.assertEqual(result["modules"]["observability"]["blocked_by"], ["gke"])
        self.assertNotIn(("up", "gke"), self.writes)
        checkpoint = json.loads((self.volume / "environment.json").read_text())["stacks"]
        self.assertEqual(checkpoint["gke"]["phase"], "initialized")
        for name in ("runner-infra", "valkey", "alloydb"):
            self.assertEqual(checkpoint[name]["phase"], "ready")
        self.assertEqual(self.run_env("create")["changed"], ["gke", "observability"])

    def test_parallel_checks_deduplicate_and_do_not_write_or_disclose_exceptions(self):
        self.run_env("create")
        original = list(self.writes)
        together = threading.Barrier(3, timeout=5)

        def probe(name, client):
            together.wait()
            if name == "api":
                raise ValueError("private diagnostic")
            return name == "gke"

        with patch.object(checks, "probe", side_effect=probe) as call:
            result = self.run_env("test", "--check", "api", "--check", "api", "--check", "gke",
                                  "--check", "runner", code=4)
        self.assertEqual(call.call_count, 3)
        self.assertNotIn("private diagnostic", json.dumps(result))
        self.assertEqual({k: v["status"] for k, v in result["checks"].items()},
                         dict(api="BLOCKED", gke="VERIFIED", runner="FAILED"))
        self.assertEqual(self.writes, original)
        self.assertEqual(self.run_env("status")["phase"], "ready")
        (self.volume / "active.json").write_text("{}")
        with patch.object(checks, "probe") as call:
            self.run_env("test", code=3)
            call.assert_not_called()

    def test_four_independent_sizing_plans_never_apply(self):
        self.run_env("create", "--rehearsal-release", str(uuid.uuid4()))
        record = json.loads((self.volume / "environment.json").read_text())
        before = list(self.writes)
        self.run_env("test", "--plan-sizing", "step", code=3)
        (self.volume / record["id"] / "initialized").write_text("{}")
        together = threading.Barrier(4, timeout=5)

        def preview(req, client):
            self.assertTrue(rehearsal.enabled.get())
            self.assertEqual(req["release_id"], client.release_id)
            together.wait()
            return {"evidence": "checked"}

        with (patch.object(checks.dispatch, "source", return_value=("a"*40, "b"*64)),
              patch.object(checks.runner_ops, "pool", return_value=Pool().data),
              patch.object(checks.infra_ops, "preview", side_effect=preview)):
            for direction in ("step", "restore"):
                result = self.run_env("test", "--plan-sizing", direction)
                self.assertEqual(result["status"], "PLANNED")
                self.assertEqual(set(result["plans"]), {"clickhouse", "valkey", "alloydb", "gke"})
                for name, plan in result["plans"].items():
                    doc = json.loads((self.volume / ("plan-" + plan["plan_id"] + ".json")).read_text())
                    self.assertEqual(doc["request"]["component"], name)
                    self.assertEqual(fixture.plan.digest(doc), plan["digest"])
                    if name == "gke":
                        self.assertEqual(doc["request"]["options"], {"node_limit": 3 if direction == "step" else 4})
        self.assertFalse(rehearsal.enabled.get())
        self.assertEqual(self.writes, before)

    def test_injected_latency_baseline(self):
        def delayed(command, cwd, **kw):
            if command[1] in ("up", "destroy") and "--preview-only" not in command:
                time.sleep(0.04)
            return self.pulumi(command, cwd, **kw)

        def probe(name, client):
            time.sleep(0.04)
            return True

        with patch.object(subprocess, "run", side_effect=delayed), patch.object(checks, "probe", side_effect=probe):
            for jobs in ("1", "4"):
                elapsed = {}
                for verb in ("create", "test", "destroy"):
                    result = self.run_env(verb, "--jobs", jobs)
                    timing = result["checks" if verb == "test" else "modules"]
                    self.assertEqual(len(timing), len(checks.CHECKS) if verb == "test" else 6)
                    self.assertTrue(all(t["elapsed_us"] > 0 for t in timing.values()))
                    elapsed[verb] = result["command_us"] // 1000
                print("ultra injected 40ms jobs=" + jobs, elapsed)
                self.data.clear()  # separate disposable Pulumi backend per generation

    def test_rehearsal_bootstrap_is_single_candidate_and_generation(self):
        release = str(uuid.uuid4())
        setup = ("--rehearsal-release", release)
        with patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-regular"):
            self.run_env("create", *setup, code=3)
        self.assertFalse(self.writes)
        self.run_env("create", *setup, "--module", "network")
        self.run_env("create", "--rehearsal-release", str(uuid.uuid4()), code=3)
        self.run_env("create", *setup)
        record = json.loads((self.volume / "environment.json").read_text())
        db = record["stacks"]["alloydb"]["config"]
        self.assertIn('cp:availabilityType: "REGIONAL"', db)
        self.assertIn("cp:readPool: true", db)
        self.assertIn("cp:readNodes: 1", db)
        with patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-mock-other"):
            self.run_env("create", code=3)
        def bootstrap(component, tag="mock-v1", rid=release):
            return self.invoke("plan", component, "deploy", "--tag", tag, "--sha256", "a"*64,
                               "--release-id", rid, "--options", '{"bootstrap":true}')
        with patch("release.dispatch.perform", return_value={"migrations": {}}) as deploy:
            self.assertEqual(bootstrap("migrate", rid=str(uuid.uuid4()))[0], 3)
            self.assertEqual(bootstrap("migrate", tag="v1")[0], 3)
            deploy.assert_not_called()
            code, plan = bootstrap("migrate")
            self.assertEqual(code, 0, plan)
            args = ("apply", plan["plan_id"], "--reason", "initial", "--digest", plan["digest"])
            self.assertEqual(self.invoke(*args)[0], 0)
            self.assertEqual(self.invoke(*args)[0], 0)
            self.assertEqual(sum(x.args[0]["action"] == "deploy" for x in deploy.call_args_list), 1)
            self.assertEqual(bootstrap("migrate")[0], 3)
            self.assertEqual(bootstrap("api", tag="mock-v2")[0], 3)
            (self.volume / record["id"] / "initialized").write_text("{}")
            self.assertEqual(bootstrap("envoy")[0], 3)
        self.assertFalse(rehearsal.enabled.get())
        self.run_env("destroy")

    def test_rehearsal_reads_quoted_integers_from_pulumi_checkpoints(self):
        for module, key, option, old, new in (
            ("gke", "nodeLimit", "node_limit", 4, 3),
            ("alloydb", "readNodes", "read_nodes", 1, 2),
            ("valkey", "replicas", "replicas", 1, 2),
        ):
            config = f'config:\n  cp:environment: ultra\n  cp:{key}: "{old}"\n'
            changed = rehearsal.sized(module, config, {option: new})
            self.assertIn(f"cp:{key}: {new}\n", changed)
            with self.assertRaisesRegex(ValueError, "unrecognized"):
                rehearsal.sized(module, config.replace(f'"{old}"', '"99"'), {option: new})

    def test_rehearsal_capacity_changes_are_bounded_and_temporary_until_confirmed(self):
        gke = rehearsal.initial("gke", (run.ROOT / "gke/Pulumi.ultra.yaml").read_text())
        self.assertIn("cp:nodeMinimum: 3\n", gke)
        self.assertIn("cp:nodeLimit: 4\n", gke)
        reduced = rehearsal.sized("gke", gke, {"node_limit": 3})
        self.assertIn("cp:nodeMinimum: 3\n", reduced)
        self.assertEqual(rehearsal.sized("gke", reduced, {"node_limit": 4}), gke)
        for limit in (2, 5):
            with self.assertRaisesRegex(ValueError, "outside reviewed"):
                rehearsal.sized("gke", gke, {"node_limit": limit})
        path = run.ROOT / "alloydb/Pulumi.ultra.yaml"
        original = path.read_text()
        self.run_env("create", "--module", "alloydb")
        self.run_env("create", "--rehearsal-release", str(uuid.uuid4()), code=3)
        self.assertEqual(path.read_text(), original)
        token = rehearsal.enabled.set(True)
        self.addCleanup(rehearsal.enabled.reset, token)
        with patch.object(isolation, "personal", return_value=True):
            with self.assertRaisesRegex(ValueError, "outside reviewed"):
                with rehearsal.preview_config("alloydb", {"cpus": 16}):
                    self.fail("oversized change")
            with self.assertRaises(TimeoutError):
                with rehearsal.preview_config("alloydb", {"cpus": 4}):
                    self.assertIn("cp:cpus: 4", path.read_text())
                    raise TimeoutError()
        self.assertEqual(path.read_text(), original)
        raw = (run.ROOT / "observability/Pulumi.ultra.yaml").read_text()
        with self.assertRaises(ValueError):
            rehearsal.sized("observability", raw, {"storage_gib": 110})
        with self.assertRaisesRegex(ValueError, "one resource dimension"):
            rehearsal.sized("observability", raw, {"cpu": "1100m", "memory": "2304Mi"})
        updated = rehearsal.sized("observability", raw, {"cpu": "1100m", "memory": "2Gi"})
        self.assertIn('cp:cpu: "1100m"', updated)
        self.assertIn("cp:storageGiB: 100", updated)

    def test_interrupted_stack_init_restores_approved_regional_shape(self):
        self.timeout = "init-alloydb"
        path = run.ROOT / "alloydb/Pulumi.ultra.yaml"
        default = path.read_text()
        self.run_env("create", "--module", "alloydb", "--rehearsal-release", str(uuid.uuid4()), code=3)
        self.timeout = None
        path.write_text(default)
        self.run_env("create", "--module", "alloydb")
        self.assertIn('cp:availabilityType: "REGIONAL"', path.read_text())
        self.assertIn("cp:readPool: true", path.read_text())
        self.assertEqual(self.writes.count(("up", "alloydb")), 1)

    def test_private_cluster_cleanup_retains_network_until_host_detaches(self):
        order = self.run_env("create", "--module", "observability")["changed"]
        self.assertEqual(order, ["network", "gke", "observability"])
        result = self.run_env("destroy", "--keep-network")
        self.assertEqual(result["changed"], ["observability", "gke"])
        self.assertEqual(result["phase"], "destroying")
        self.assertEqual(result["retained"], ["network"])
        self.assertTrue(self.vpc)
        self.run_env("create", "--module", "gke", code=3)
        self.assertEqual(self.run_env("destroy", "--keep-network")["changed"], [])
        self.assertEqual(self.run_env("destroy")["changed"], ["network"])
        self.assertEqual(self.run_env("status")["phase"], "absent")
        self.assertEqual(len(self.writes), 6)

    def test_recover_only_after_confirmed_failed_update_and_empty_stack(self):
        self.run_env("recover", code=3)
        self.run_env("create", "--module", "gke")
        self.previous = self.history["gke"].copy()
        self.run_env("recover", code=3)
        self.run_env("destroy", "--keep-network")
        self.run_env("recover", code=3)
        self.previous["result"] = "failed"
        self.ambiguous = True
        self.run_env("recover", code=3)
        self.ambiguous = False
        self.assertEqual(self.run_env("recover")["changed"], [])
        self.assertEqual(self.writes, [("up", "network"), ("up", "gke"), ("destroy", "gke")])
        self.assertEqual(self.run_env("create", "--module", "gke")["changed"], ["gke"])
        self.assertEqual(self.run_env("destroy")["changed"], ["gke", "network"])

    def test_partial_gke_recovery_preserves_every_existing_resource(self):
        self.run_env("create", "--module", "network")
        self.timeout = "up"
        self.run_env("create", "--module", "gke", code=5)
        self.history["gke"]["result"] = "failed"
        self.timeout = None
        original, = self.data["gke"]
        group = "rbac.authorization.k8s.io"
        name = "autoscaler-next"
        meta = dict(name=name, namespace="ultra")
        resources = []
        for obj, grant in (
                ("Role", dict(rules=[
                    dict(apiGroups=["coordination.k8s.io"], resources=["leases"],
                         resourceNames=[name], verbs=["get", "update"]),
                    dict(apiGroups=[""], resources=["pods"], verbs=["list"])])),
                ("RoleBinding", dict(roleRef=dict(apiGroup=group, kind="Role", name=name),
                                     subjects=[dict(kind="ServiceAccount", **meta)]))):
            kind = f"kubernetes:{group}/v1:{obj}"
            resources.append(dict(type=kind, urn=f"urn:pulumi:ultra::cp-gke::{kind}::scaler",
                                  inputs=dict(metadata=meta, kind=obj, **grant)))

        def partial(command, cwd, **kw):
            if command[1] in ("preview", "up"):
                self.assertIn("--refresh", command)
                self.assertEqual(cwd.name, "gke")
            if command[1] == "preview":
                steps = [dict(op="refresh", urn=original["urn"], oldState=original, newState=original)]
                steps.extend(dict(op="create", urn=r["urn"], newState=r) for r in resources)
                output = dict(steps=steps, changeSummary=dict(create=2, same=1))
                return subprocess.CompletedProcess(command, 0, json.dumps(output))
            result = self.pulumi(command, cwd, **kw)
            if command[1] == "up":
                self.data["gke"].extend(dict(r, id=r["type"]) for r in resources)
            return result

        with patch.object(subprocess, "run", side_effect=partial):
            result = self.run_env("recover", "--complete-rbac")
            self.assertEqual(result["changed"], ["gke"])
            self.assertEqual(self.run_env("status")["phase"], "ready")
            self.run_env("recover", "--complete-rbac", code=3)
        self.assertEqual(self.data["gke"][0], original)
        self.assertEqual(len(self.writes), 3)

    def test_rbac_recovery_refuses_drift_escalation_and_unrelated_resources(self):
        from release.lifecycle import check_rbac_recovery

        prefix = "urn:pulumi:ultra::cp-gke::"
        original = prefix + "gcp:container/cluster:Cluster::cluster"
        expected = {original: ["cluster-id"]}
        live = dict(urn=original, op="refresh", oldState=dict(id="cluster-id"), newState=dict(id="cluster-id"))
        name = "autoscaler-next"
        group = "rbac.authorization.k8s.io"
        details = dict(kind="RoleBinding", metadata=dict(name=name, namespace="ultra"),
                       roleRef=dict(apiGroup=group, kind="Role", name=name),
                       subjects=[dict(kind="ServiceAccount", name=name, namespace="ultra")])
        binding = dict(urn=prefix+f"kubernetes:{group}/v1:RoleBinding::scaler", op="create",
                       newState=dict(inputs=details))
        self.assertEqual(check_rbac_recovery([live, binding], expected), {binding["urn"]})
        builtin = prefix + "pulumi:providers:pulumi::default"
        self.assertEqual(check_rbac_recovery([live, binding], {**expected, builtin: ["id"]}), {binding["urn"]})
        for missing in ("pulumi:providers:gcp::gke", "pulumi:providers:pulumi::other", "kubernetes:core/v1:Service::api"):
            with self.assertRaises(ValueError):
                check_rbac_recovery([live, binding], {**expected, prefix + missing: ["id"]})
        for steps in ([binding], [live], [live, binding, binding], [live, dict(binding, op="replace")],
                      [live, dict(binding, urn=original)], [dict(live, newState=dict(id="other")), binding]):
            with self.assertRaises(ValueError):
                check_rbac_recovery(steps, expected)
        details["roleRef"]["kind"] = "ClusterRole"
        with self.assertRaises(ValueError):
            check_rbac_recovery([live, binding], expected)
        self.run_env("create", "--module", "gke")
        self.run_env("recover", "--complete-rbac", code=3)
        self.assertEqual(len(self.writes), 2)

    def test_masked_ca_resolves_only_the_public_certificate(self):
        import base64
        self.run_env("create", "--module", "gke")
        cert = base64.b64encode(b"-----BEGIN CERTIFICATE-----").decode()
        data = dict(run.read("ultra", "gke"), certificate="[secret]")

        def single_output(command, **kw):
            if command[1:3] == ["stack", "output"]:
                self.assertEqual(command[3:6], ["certificate", "--json", "--show-secrets"])
                return subprocess.CompletedProcess(command, 0, json.dumps(cert))
            return self.pulumi(command, **kw)

        with patch.object(run, "read", return_value=data), patch.object(subprocess, "run", side_effect=single_output):
            self.assertEqual(self.run_env("status")["phase"], "ready")
            config = json.loads((run.ROOT / "ultra.json").read_text())
            self.assertEqual(config["clusters"][0]["cluster"]["certificate-authority-data"], cert)
            cert = "[secret]"
            self.run_env("status", code=3)

    def test_telemetry_recovery_rejects_new_disks_or_foreign_services(self):
        from release.lifecycle import check_recovery

        prefix = "urn:pulumi:ultra::cp-observability::"
        disk = prefix + "gcp:compute/disk:Disk::telemetry"
        expected = {disk: ["disk"], prefix + "pulumi:providers:random::default_4_0_0": ["provider"]}
        live = dict(urn=disk, op="refresh", oldState=dict(id="disk"), newState=dict(id="disk"))
        meta = dict(namespace="ultra", name="otel-collector-internal")
        svc = dict(op="create", urn=prefix + "kubernetes:core/v1:Service::otel",
                   newState=dict(inputs=dict(metadata=meta)))
        self.assertEqual(check_recovery("observability", [live, svc], expected), {svc["urn"]})
        for step in (dict(svc, urn=disk + "-extra"), dict(svc, op="replace"),
                     dict(svc, newState=dict(inputs=dict(metadata=dict(name="api-internal"))))):
            with self.assertRaises(ValueError):
                check_recovery("observability", [live, step], expected)
        self.run_env("create", "--module", "observability")
        self.run_env("recover", "--complete-telemetry", code=3)
        self.assertEqual(len(self.writes), 3)

    def test_kubernetes_tunnel_accepts_only_loopback_high_ports(self):
        with patch.dict(os.environ, CP_ULTRA_KUBE_PROXY_PORT="12456"):
            self.assertEqual(isolation.private_proxy(), {"proxy-url": "socks5://127.0.0.1:12456"})
        for port in ("", "1023", "65536", "remote:443", "4444/path"):
            with patch.dict(os.environ, CP_ULTRA_KUBE_PROXY_PORT=port), self.assertRaises(ValueError):
                isolation.private_proxy()

        with patch.dict(os.environ, CP_ULTRA_KUBE_PROXY_PORT="80"):
            self.run_env("create", "--module", "gke", code=3)
        self.assertFalse(self.writes)

    def test_missing_scaler_access_blocks_preview_without_dispatch(self):
        self.run_env("create", "--module", "network")
        for url, message in (("", "endpoint is not configured"),
                             ("https://autoscaler.stage.internal", "unexpected ultra scaler endpoint"),
                             ("https://autoscaler.ultra.internal", "authentication is not configured")):
            with patch.dict(os.environ, CP_SCALER_URL=url):
                code, result = self.invoke("plan", "runner", "reserve", "--count", "1", "--ttl", "5m")
            self.assertEqual(code, 3, result)
            self.assertIn(message, result["reason"])
            self.assertNotIn("stage.internal", json.dumps(result))
        self.assertFalse((self.volume / "active.json").exists())
        self.assertEqual(self.writes, [("up", "network")])

    def test_iam_operator_plan_and_write_once(self):
        self.run_env("create", "--module", "gke")
        pool = Pool()
        pool.env, pool.region = "ultra", fixture.mac.REGION
        def client(ctx, release_id):
            pool.release_id = release_id
            return pool
        with patch.object(engine, "new_client", side_effect=client):
            code, doc = self.invoke("plan", "runner", "reserve", "--count", "3", "--ttl", "30m")
            self.assertEqual(code, 0, doc)
            args = ("apply", doc["plan_id"], "--reason", "capacity", "--digest")
            self.assertEqual(self.invoke(*args, "0"*64)[0], 3)
            self.deny = True
            self.assertEqual(self.invoke(*args, doc["digest"])[0], 3)
            self.assertFalse(pool.writes)
            self.deny = False
            code, result = self.invoke(*args, doc["digest"])
            self.assertEqual((code, result["status"]), (6, "ACCEPTED"))
            self.run_env("destroy", code=3)
            pool.data.update(instances=3, ready=3, inflight=0, compatible_inflight=0)
            code, final = self.invoke("operation", "get", result["request_id"])
            self.assertEqual((code, final["status"]), (0, "VERIFIED"))
            self.assertEqual(self.invoke(*args, doc["digest"])[1]["digest"], doc["digest"])
            self.assertEqual(len(pool.writes), 1)

    def test_read_only_or_denied_or_preexisting(self):
        self.deny = True
        self.run_env("create", code=3)
        self.deny, self.foreign = False, True
        self.run_env("create", code=3)
        self.run_env("destroy", code=3)
        self.foreign = False
        del os.environ["CP_RELEASE_BUCKET"]
        self.run_env("create", code=3)
        self.path.write_text(json.dumps(fixture.mac.binding(fixture.EMAIL, fixture.TOOL)))
        self.run_env("destroy", code=3)
        self.assertFalse(self.commands)

    def test_timeout_requires_exact_history_before_reconciliation(self):
        self.timeout = "up"
        self.run_env("create", "--module", "network", code=5)
        item = self.history["network"]
        original, item["message"] = item["message"], "different"
        self.run_env("create", "--module", "network", code=3)
        item["message"] = original
        self.assertEqual(self.run_env("create", "--module", "network")["changed"], [])
        self.timeout = "destroy"
        self.run_env("destroy", code=5)
        self.assertEqual(self.run_env("destroy")["phase"], "absent")
        self.assertEqual(self.writes, [("up", "network"), ("destroy", "network")])

    def test_protected_preview_is_not_applied_and_empty_stack_can_be_retired(self):
        self.bad_preview = True
        self.run_env("create", "--module", "network", code=3)
        self.run_env("destroy")
        self.assertFalse(self.writes)

    def test_refuse_changed_identity_pending_provider_and_foreign_delete(self):
        self.run_env("create", "--module", "network")
        self.ambiguous = True
        self.run_env("destroy", code=3)
        self.ambiguous = False
        self.data["network"][0]["id"] = "other"
        self.run_env("destroy", code=3)
        self.data["network"][0]["id"] = "network"
        self.bad_delete = True
        self.run_env("destroy", code=3)
        self.bad_delete = False
        self.vpc = "other"
        self.run_env("destroy", code=3)
        self.assertEqual(self.writes, [("up", "network")])

    def test_service_peering_denial_stops_before_the_first_write(self):
        self.missing_permissions.add("servicenetworking.services.addPeering")
        result = self.run_env("create", "--module", "network", code=3)
        self.assertIn("servicenetworking.services.addPeering", result["reason"])
        self.assertFalse(self.commands)
        self.assertFalse((self.volume / "environment.json").exists())
        self.assertFalse(self.run_env("preview")["executable"])
        self.assertFalse(self.writes)

    def test_confirmed_partial_creation_can_only_be_cleaned_up(self):
        self.timeout = "up"
        self.run_env("create", "--module", "network", code=5)
        self.history["network"]["result"] = "failed"
        self.missing_permissions.add("servicenetworking.services.addPeering")
        self.run_env("create", "--module", "network", code=3)
        self.assertEqual(self.run_env("destroy")["changed"], ["network"])
        self.assertEqual(self.writes, [("up", "network"), ("destroy", "network")])

    def test_unbound_or_wrong_scope_never_calls_pulumi(self):
        for key, value in (("CP_OPS_ISOLATED", "0"), ("CP_REGION", "foreign"),
                           ("CP_ENVIRONMENT", "dev"), ("CP_ENVIRONMENT", "stage"),
                           ("CP_ENVIRONMENT", "prod"), ("GOOGLE_APPLICATION_CREDENTIALS", "external")):
            with patch.dict(os.environ, {key: value}):
                self.run_env("create", "--module", "network", code=3)
        self.assertFalse(self.commands)

    def test_network_overlap_and_incomplete_pagination(self):
        with patch.dict(os.environ, CP_REGION=fixture.mac.REGION):
            cloud = mac_cloud.Cloud("token")
            with patch.object(cloud, "pages", return_value=[{"zone": {"subnetworks": [
                    {"ipCidrRange": "10.0.0.0/8"}]}}]):
                with self.assertRaisesRegex(ValueError, "conflict"):
                    cloud.ranges(110)
            with patch("release.runner_clients.request", return_value=dict(nextPageToken="stuck")):
                with self.assertRaisesRegex(ValueError, "incomplete"):
                    list(cloud.pages("/global/routes", "items"))
