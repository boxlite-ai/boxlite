"""Real CLI and generation scheduler with injected GCE, gcloud and Pulumi."""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import uuid
from unittest import TestCase
from unittest.mock import patch

import test_lifecycle as fixture
import test_workstation as mac
from cpctrl import cli, management
from infra import isolation, run
from release import lifecycle, state


class Management(TestCase):
    def setUp(self):
        self.read = run.read
        fixture.Lifecycle.setUp(self)
        self.vm = True
        self.runner = False
        self.zone = "us-east5-a"
        self.ip = "10.110.0.17"
        self.raw = Path.home().resolve() / "vm"
        self.raw.mkdir(mode=0o700)
        self.uid = self.raw / "loginuid"
        self.uid.write_text("107501")
        self.enterContext(patch.object(management, "LOGIN_UID", self.uid))
        self.enterContext(patch.object(isolation, "MANAGEMENT_ROOT", self.raw))
        self.enterContext(patch.object(management.platform, "system", return_value="Linux"))
        self.enterContext(patch.object(management.platform, "machine", return_value="x86_64"))
        self.meta = {"instance/name": "ultra-management", "instance/id": "13579",
                     "instance/zone": "zones/" + self.zone, "project/project-id": mac.PROJECT,
                     "instance/network-interfaces/0/ip": self.ip,
                     "instance/service-accounts/default/email": "ultra-management" + isolation.DOMAIN}
        self.enterContext(patch.object(management, "metadata", side_effect=self.meta.__getitem__))
        self.mac("create", "--module", "network")
        self.ticket = self.mac("export-network", "--zone", self.zone)
        self.assertEqual(self.ticket["handoff"]["stage"], "attached")
        self.env = dict(CP_STATE_ROOT=str(self.raw), CP_ENVIRONMENT="ultra", CP_REGION=mac.mac.REGION,
                        CP_GCP_PROJECT=mac.PROJECT, CP_MANAGEMENT_SHA256="c"*64, CP_ULTRA_MANAGEMENT_IP=self.ip,
                        CP_RELEASE_BUCKET="ultra-private", CP_NATIVE_DISPATCH_PORT="50052",
                        CP_SYSTEM_IMAGE=f"projects/{mac.PROJECT}/global/images/ultra-linux",
                        CP_DATA_IMAGE=f"projects/{mac.PROJECT}/global/images/ultra-data")
        self.path_vm = self.raw / "ultra/environment.json"

    def google(self, url, token, *, method="GET", **kwargs):
        if url.endswith("/instances/ultra-management"):
            if not self.vm:
                return None
            return dict(id="13579", status="RUNNING", description=self.vpc,
                        labels={"boxlite-stage": "ultra", "boxlite-role": "management"},
                        serviceAccounts=[dict(email=self.meta["instance/service-accounts/default/email"])],
                        networkInterfaces=[dict(network=f"/projects/{mac.PROJECT}/global/networks/ultra",
                            subnetwork=f"/projects/{mac.PROJECT}/regions/us-east5/subnetworks/ultra")])
        if url.endswith("/subnetworks/ultra") and "secondaryIpRanges" in kwargs["fields"]:
            return dict(network=f"/projects/{mac.PROJECT}/global/networks/ultra", ipCidrRange="10.110.0.0/16",
                        secondaryIpRanges=[dict(rangeName="pods", ipCidrRange="10.111.0.0/16")])
        if url.endswith("/aggregated/instances") and self.runner:
            return dict(items={self.zone: dict(instances=[dict(name="ultra-next-p1-0001")])})
        return fixture.Lifecycle.google(self, url, token, method=method, **kwargs)

    def pulumi(self, command, cwd, env, **kwargs):
        if not isolation.managed():
            return fixture.Lifecycle.pulumi(self, command, cwd, env, **kwargs)
        self.assertFalse(isolation.personal())
        self.assertNotEqual(cwd.name, "network")
        self.assertNotIn("CP_PERSONAL_RUN", env)
        self.assertEqual(env["CP_MANAGED_RUN"], env["CP_LOCAL_RUN"])
        self.assertEqual(json.loads(env["CP_BOUND_NETWORK"])["cidr"], "10.110.0.0/16")
        self.assertTrue(env["PULUMI_BACKEND_URL"].startswith((self.raw / "ultra").as_uri() + "/"))
        if command[1] != "stack":
            self.assertEqual(env["CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"], "ultra-infra" + isolation.DOMAIN)
        if command[1:3] == ["stack", "output"]:
            return subprocess.CompletedProcess(command, 0, json.dumps(self.output(cwd.name)))
        # Shared fake Pulumi records the operation order, stack inventory and
        # ambiguous failures. Feed its Mac-specific harness an isolated view.
        simulated = dict(env, CP_PERSONAL_RUN=env["CP_MANAGED_RUN"],
                         PULUMI_BACKEND_URL=self.volume.as_uri() + "/fake")
        return fixture.Lifecycle.pulumi(self, command, cwd, simulated, **kwargs)

    def output(self, name):
        result = dict(project=mac.PROJECT, region=mac.mac.REGION, module=name, environment="ultra")
        result.update({
            "gke": dict(cluster="ultra", namespace="ultra", endpoint=self.ip, certificate="ca",
                        api="https://api.ultra.internal:8443", envoy="redis://envoy.ultra.internal:6379"),
            "alloydb": dict(cluster=f"projects/{mac.PROJECT}/locations/us-east5/clusters/ultra"),
            "observability": dict(otlp="http://otel.ultra.internal:4318", clickhouse="clickhouse.ultra.svc.cluster.local"),
            "runner-infra": dict(bucket="ultra-private", template="ultra-runner-v1", template_version="v1"),
            "valkey": dict(instance="ultra-valkey"),
        }[name])
        return result

    def mac(self, verb, *opts, payload=None, code=0):
        with patch.object(sys, "stdin", io.StringIO(json.dumps(payload))):
            status, data = mac.Mac.invoke(self, "env", verb, "ultra", *opts)
        self.assertEqual(status, code, data)
        return data

    def invoke(self, *args, payload=None, code=0):
        out = io.StringIO()
        with patch.dict(os.environ, self.env), patch.object(sys, "stdin", io.StringIO(json.dumps(payload))), \
                patch.object(run, "read", self.read), contextlib.redirect_stdout(out):
            status = cli.main(["--managed-ultra", "--output", "json", *args])
        self.assertNotIn(mac.PROJECT, out.getvalue())
        self.assertNotIn(self.ip, out.getvalue())
        self.assertIsNone(isolation.management.get())
        self.assertNotIn("CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT", os.environ)
        self.assertEqual(status, code, out.getvalue())
        return json.loads(out.getvalue())

    def attach(self):
        return self.invoke("env", "import-network", "ultra", payload=self.ticket)

    def test_publisher_verifies_handoff_disk_pins_and_preserves_network_owner(self):
        self.attach()
        self.uid.write_text("107502")
        self.meta.update({"instance/attributes/cp-pack-generation": self.ticket["handoff"]["generation"],
                          "instance/disks/1/device-name": "ultra-management-work"})
        self.env.update(CP_MANAGEMENT_BOOT_ID="41", CP_MANAGEMENT_WORK_ID="42")
        original = self.path_vm.read_bytes()
        result = self.invoke("env", "publisher", "ultra")
        self.assertEqual(result["generation"], self.ticket["handoff"]["generation"])
        self.assertEqual(result["disks"], ["41", "42"])
        self.assertEqual(result["instance"], self.meta["instance/id"])
        self.assertEqual(self.path_vm.read_bytes(), original)
        self.invoke("env", "destroy", "ultra", code=3)
        self.meta["instance/id"] = "11"
        self.invoke("env", "publisher", "ultra", code=3)
        self.meta["instance/id"] = "13579"
        self.meta["instance/attributes/cp-pack-generation"] = str(uuid.uuid4())
        self.invoke("env", "publisher", "ultra", code=3)
        self.assertEqual(self.path_vm.read_bytes(), original)

    def test_private_issuer_is_opt_in_for_a_native_management_generation(self):
        self.env["CP_RUNNER_ISSUER"] = "1"
        self.attach()
        self.invoke("env", "create", "ultra", "--module", "gke")
        self.assertIn("cp:runnerIssuer: true", state.read(self.path_vm)["stacks"]["gke"]["config"])

    def test_network_handoff_parallel_create_and_return(self):
        self.assertEqual(self.mac("status")["phase"], "delegated")
        self.mac("destroy", code=3)
        self.attach()
        self.attach()
        self.invoke("env", "create", "ultra", "--module", "network", code=3)
        ready = self.invoke("env", "create", "ultra", "--jobs", "2")
        self.assertEqual(set(ready["changed"]), set(run.DEPENDENCIES) - {"network"})
        self.assertEqual(self.invoke("env", "status", "ultra")["phase"], "ready")
        self.assertIn("cp:nativeDispatchPort: 50052", state.read(self.path_vm)["stacks"]["gke"]["config"])
        self.assertNotIn("runnerIssuer", state.read(self.path_vm)["stacks"]["gke"]["config"])
        self.invoke("env", "destroy", "ultra", code=3)
        self.runner = True
        self.invoke("env", "destroy", "ultra", "--keep-network", code=3)
        self.assertFalse(any(op == "destroy" for op, _ in self.writes))
        self.runner = False
        result = self.invoke("env", "destroy", "ultra", "--keep-network")
        self.assertEqual(result["handoff"], dict(self.ticket["handoff"], stage="retained"))
        self.assertNotIn(("destroy", "network"), self.writes)
        self.mac("reclaim-network", payload=result, code=3)
        self.vm = False
        self.mac("reclaim-network", payload=self.ticket, code=3)
        self.mac("reclaim-network", payload=result)
        self.assertEqual(self.mac("destroy")["phase"], "absent")

    def test_foreign_host_channel_and_provider_rejected(self):
        for key, value in (("CP_RELEASE_BUCKET", "ultra-mock-test"), ("CLOUDSDK_CONFIG", "/tmp"),
                           ("GITHUB_ACTIONS", "true"), ("CP_REGION", "us-west1"),
                           ("GOOGLE_APPLICATION_CREDENTIALS", "/tmp/test")):
            with patch.dict(self.env, {key: value}):
                self.invoke("env", "import-network", "ultra", payload=self.ticket, code=3)
        for key in ("instance/id", "instance/name", "instance/service-accounts/default/email", "project/project-id"):
            with patch.dict(self.meta, {key: "other"}):
                self.invoke("env", "import-network", "ultra", payload=self.ticket, code=3)
        for key in ("host", "generation", "network", "stage"):
            tampered = dict(self.ticket, handoff=dict(self.ticket["handoff"], **{key: "invalid"}))
            self.invoke("env", "import-network", "ultra", payload=tampered, code=3)
        self.assertFalse(self.path_vm.exists())
        self.assertEqual(self.writes, [("up", "network")])

    def test_unknown_delivery_reconciled_without_second_apply(self):
        self.attach()
        self.timeout = "up"
        self.invoke("env", "create", "ultra", "--module", "gke", code=5)
        self.timeout = None
        self.invoke("env", "create", "ultra", "--module", "gke")
        self.assertEqual(self.writes.count(("up", "gke")), 1)
        self.vpc = "cpctrl/" + str(uuid.uuid4())
        self.invoke("env", "status", "ultra", code=3)
        self.invoke("env", "destroy", "ultra", "--keep-network", code=3)
        self.assertEqual(len(self.writes), 2)

    def test_native_bootstrap_cannot_switch_candidate_or_repeat_after_binding(self):
        self.attach()
        self.invoke("env", "create", "ultra")
        args = cli.parser().parse_args(["--managed-ultra", "plan", "api", "deploy"])
        with patch.dict(os.environ, self.env), management.session(args) as (ctx, _):
            self.assertEqual(os.environ["CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT"], "ultra-release" + isolation.DOMAIN)
            req = dict(environment="ultra", component="api", action="deploy", tag="native-one",
                       sha256="a"*64, options={"bootstrap": True}, release_id=str(uuid.uuid4()),
                       request_id=str(uuid.uuid4()))
            lifecycle.managed_ticket(ctx, req, reserve=True)
            lifecycle.managed_ticket(ctx, req)
            for bad in (dict(tag="mock-v1"), dict(sha256="b"*64), dict(request_id=str(uuid.uuid4())),
                        dict(release_id=str(uuid.uuid4()))):
                with self.assertRaises(ValueError):
                    lifecycle.managed_ticket(ctx, {**req, **bad})
            bind = dict(req, component="runner", action="bind", options={}, request_id=str(uuid.uuid4()))
            with self.assertRaises(ValueError):
                lifecycle.managed_ticket(ctx, dict(bind, sha256="c"*64))
            lifecycle.managed_ticket(ctx, bind)
            lifecycle.finish_managed(ctx, bind)
            with self.assertRaises(ValueError):
                lifecycle.managed_ticket(ctx, req)

    def test_loginuid_ignores_caller_supplied_names_and_rejects_unknown_ids(self):
        with patch.dict(os.environ, USER="other", SUDO_UID="10001", CP_OPS_ACTOR="spoof"):
            self.assertEqual(management.login_uid(), 107501)
            for value in ("0", "4294967295", "unset", "-1", "", str(os.getuid())):
                self.uid.write_text(value)
                with self.assertRaises(ValueError):
                    management.login_uid()

    def test_parallel_reads_propagate_identity_and_do_not_cache_failures(self):
        from threading import Barrier
        from types import SimpleNamespace
        args = SimpleNamespace(env="ultra", region=None, command="status", component=None)
        self.attach()
        with patch.dict(os.environ, self.env), management.session(args) as (ctx, _):
            barrier = Barrier(2, timeout=5)

            def inspect(key):
                self.assertTrue(isolation.managed())
                self.assertEqual(isolation.management.get(), ctx.actor)
                barrier.wait()
                return key

            keys = ["gke", "network"]
            self.assertEqual(run.stack_reads(keys, inspect), {k: k for k in keys})
            with self.assertRaisesRegex(ValueError, "stack drift"):
                run.stack_reads(keys, self.fail_read)
            self.assertEqual(run.stack_reads(keys, inspect), {k: k for k in keys})

    @staticmethod
    def fail_read(key):
        if key == "gke":
            raise ValueError("stack drift")

    def test_engine_uses_gke_impersonation_and_holds_initial_candidate(self):
        from release import engine, targets
        self.attach()
        with patch.object(lifecycle.batch, "run", wraps=lifecycle.batch.run) as scheduler:
            self.invoke("env", "create", "ultra")
            self.assertEqual(scheduler.call_args.args[2], 2)

        def inspect(req, client, folder):
            self.assertEqual(client.env, "ultra")
            self.assertEqual(run.read("ultra", "network")["network_id"], f"projects/{mac.PROJECT}/global/networks/ultra")
            kube = Path(os.environ["KUBECONFIG"])
            self.assertEqual(kube.parent, Path(os.environ["CLOUDSDK_CONFIG"]))
            config = json.loads(kube.read_text())
            plugin = config["users"][0]["user"]["exec"]
            self.assertEqual(plugin["command"], "gke-gcloud-auth-plugin")
            self.assertEqual(plugin["env"], [dict(name="CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT",
                                                  value="ultra-release" + isolation.DOMAIN)])
            with self.assertRaises(ValueError):
                run.cli("ultra", "network", ["stack", "output", "--json"])
            with self.assertRaises(ValueError):
                run.cli("ultra", "gke", ["up", "--yes"])
            return {"target": {}}

        args = ["--tag", "native-one", "--sha256", "a"*64, "--options", '{"bootstrap":true}']
        with patch.object(targets, "inspect", side_effect=inspect), \
                patch.object(engine, "_route", return_value=("VERIFIED", {})) as route:
            plan = self.invoke("plan", "api", "deploy", *args)
            self.invoke("apply", plan["plan_id"], "--digest", "b"*64, "--reason", "bootstrap", code=3)
            self.uid.write_text("107502")
            self.invoke("apply", plan["plan_id"], "--digest", plan["digest"], "--reason", "bootstrap", code=3)
            route.assert_not_called()
            self.uid.write_text("107501")
            self.invoke("apply", plan["plan_id"], "--digest", plan["digest"], "--reason", "bootstrap")
            route.assert_called_once()
            [audit] = list((self.raw / "ultra").rglob("audit-*.json"))
            event = state.read(audit)
            self.assertEqual((event["operator_uid"], event["planned_by_uid"]), (107501, 107501))
            self.assertEqual((event["component"], event["tag"], event["manifest_sha256"]),
                             ("api", "native-one", "a"*64))
            self.invoke("plan", "runner", "bind", "--tag", "native-one", "--sha256", "c"*64, code=3)
            self.invoke("plan", "runner", "bind", "--tag", "native-one", "--sha256", "a"*64)
