"""Native management access never uses workstation tokens, mock images or a checkout."""
from contextlib import nullcontext
from copy import deepcopy
import hashlib
import io
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import MagicMock, patch

from infra import isolation
from jobs import components, k8s_ops
from kubernetes import manifests
from release import candidate, dispatch, engine, private_link, runner_clients
from release.discovery import Blocked


class ManagedRelease(TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch.object(isolation, "managed", return_value=True))
        self.project = candidate.ULTRA_PROJECT
        self.bucket = "ultra-artifacts"
        self.data = json.loads((candidate.APPS / "autoscaler/tests/fixtures/release-candidate.json").read_text())
        configs, migrations = candidate.snapshots()
        self.data.update(tag="r2", configs=configs, migrations=migrations,
                         images={k: f"example.invalid/{k}@sha256:" + "1"*64 for k in configs},
                         compatibility={"minimum": "v1"}, evidence="local",
                         dependencies={"cargo_lock": "4"*64})
        self.runner = self.data["runner_next"]
        self.runner.update(native_sha256="a"*64, build_sha256="b"*64, image_digest="sha256:" + "c"*64,
                           package_uri=f"gs://{self.bucket}/releases/r2/runner-next.tar.gz")
        for key in ("system_image", "data_image"):
            self.runner[key]["path"] = f"projects/{self.project}/global/images/ultra-{key.split('_')[0]}"
        for app in ("api", "autoscaler"):
            self.data["images"][app] = (f"us-east5-docker.pkg.dev/{self.project}/ultra-images/{app}"
                                        + "@sha256:" + "3"*64)
        self.enterContext(patch.dict(os.environ, dict(
            CP_OPS_ISOLATED="1", CP_ENVIRONMENT="ultra", CP_RELEASE_BUCKET=self.bucket,
            CP_INFRA_TREE="a"*40, CP_INFRA_SHA256="b"*64, CP_REGION="us-east5",
            CP_RELEASE_IDENTITY="ultra-release" + isolation.DOMAIN,
            CP_SYSTEM_IMAGE=self.runner["system_image"]["path"], CP_DATA_IMAGE=self.runner["data_image"]["path"])))
        self.client = runner_clients.Clients("ultra", self.project, "us-east5", "test")

    def test_pinned_no_checkout_and_private_candidate(self):
        with patch("subprocess.check_output", side_effect=AssertionError):
            self.assertEqual(dispatch.source(), ("a"*40, "b"*64))
            os.environ["CP_OPS_ISOLATED"] = "0"
            with self.assertRaises(ValueError):
                dispatch.source()
        for fault in ("", "legacy", "foreign", "mixed"):
            manifest = deepcopy(self.data)
            if fault == "legacy":
                for key in ("build_sha256", "native_sha256", "image_digest"):
                    del manifest["runner_next"][key]
            if fault in ("foreign", "mixed"):
                bad = "other" if fault == "foreign" else "ultra-other"
                manifest["images"]["api"] = manifest["images"]["api"].replace("ultra-images", bad)
            raw = json.dumps(manifest).encode()
            (self.tmp / "release-candidate.json").write_bytes(raw)
            with self.subTest(fault=fault), self.assertRaises(ValueError) if fault else nullcontext():
                candidate.download("r2", hashlib.sha256(raw).hexdigest(), self.tmp, environment="ultra")

    def test_initial_boot_images_checked_for_replacement(self):
        stack = dict(project=self.project, region="us-east5", template_version=self.runner["template_version"],
                     bucket=self.bucket)
        reads = [dict(id=self.runner[k]["id"], status="READY") for k in ("system_image", "data_image")]
        with patch.object(dispatch.infra, "read", return_value=stack), patch.object(
                self.client, "gce", side_effect=reads + [dict(id="other", status="READY")]):
            dispatch.verify_initial_images(self.client, self.runner)
            with self.assertRaisesRegex(ValueError, "disk image"):
                dispatch.verify_initial_images(self.client, self.runner)

    def test_api_runtime_round_trip_excludes_sidecars_and_unknown_values(self):
        from release import operator_view
        runtime = dict(TOKIO_WORKER_THREADS=4, CP_API_PG_MIN_CONNECTIONS=8,
                       CP_API_PG_MAX_CONNECTIONS=16, CP_API_VALKEY_CONNECTIONS=4,
                       CP_API_VALKEY_PIPELINES_PER_CONNECTION=32)
        req = dict(component="api", environment="ultra", action="preview", options=dict(api_runtime=runtime))
        gke = dict(namespace="ultra", project=self.project, region="us-east5", native_dispatch_port=50052)
        def preview():
            return components.deploy(req, self.data, {"gke": gke}, None)["resources"][-1]
        dep = preview()
        pods = dep["spec"]["template"]["spec"]["containers"]
        values = [e for e in pods[0]["env"] if e["name"] in runtime]
        self.assertEqual(values, [dict(name=k, value=str(v)) for k, v in runtime.items()])
        for sidecar in pods[1:]:
            self.assertFalse({v["name"] for v in sidecar.get("env", [])} & runtime.keys())
        current = dict(resources={}, hpa=None, replicas=3)
        self.assertEqual(operator_view.options("api", current, dep, 0)["api_runtime"], runtime)
        pods[0]["env"].append(values[0])
        with self.assertRaises(ValueError):
            operator_view.options("api", current, dep, 0)
        for key, n in runtime.items():
            for invalid in (True, 0, "1", 33, n+1 if key != "TOKIO_WORKER_THREADS" else 100):
                req["options"]["api_runtime"] = {key: invalid}
                with self.assertRaises(ValueError):
                    preview()

    def test_api_uses_the_pod_uid_private_endpoint_and_separate_secret_mount(self):
        req = dict(component="api", environment="ultra", action="deploy", options={})
        gke = dict(namespace="ultra", project=self.project, region="us-east5", native_dispatch_port=50052)
        docs = manifests.resources(req, self.data, {"gke": gke})
        pod = docs[-1]["spec"]["template"]["spec"]
        [api] = pod["containers"]
        values = {v["name"]: v for v in api["env"]}
        self.assertEqual(values["POD_UID"]["valueFrom"]["fieldRef"]["fieldPath"], "metadata.uid")
        self.assertEqual(values["CP_REGION"]["value"], "us-east5")
        self.assertEqual(values["CP_GCP_PROJECT"]["value"], self.project)
        self.assertEqual(values["CP_NATIVE_DISPATCH_PORT"]["value"], "50052")
        self.assertEqual([v["containerPort"] for v in api["ports"]], [8443, 50052])
        self.assertNotIn("envFrom", api)
        keys = {"CP_DATABASE_URL", "CP_COMMERCE_PUBLIC_URL", "CP_COMMERCE_INTERNAL_URL",
                "CP_COMMERCE_TOKEN", "CP_RUNNER_RPC_PORT", "CP_LEDGER_EPOCH", "CP_CPU_BPS",
                "CP_MEMORY_BPS", "CP_REQUIRED_CAPABILITIES"}
        self.assertEqual({k: v["valueFrom"]["secretKeyRef"] for k, v in values.items()
                          if "secretKeyRef" in v.get("valueFrom", {})},
                         {k: {"name": "ultra-api", "key": k} for k in keys})
        self.assertEqual(pod["volumes"][0]["secret"]["secretName"], "ultra-api-tls")
        tls = pod["volumes"][0]["secret"]
        self.assertEqual(tls["defaultMode"], 0o440)
        self.assertEqual({v["key"]: v["path"] for v in tls["items"]},
                         {k: k for k in ("tls.crt", "tls.key", "rpc-ca.crt", "rpc.crt", "rpc.key")})
        self.assertEqual(pod["securityContext"], dict(fsGroup=65532, runAsNonRoot=True, runAsUser=65532))
        self.assertTrue(api["volumeMounts"][0]["readOnly"])
        self.assertEqual(api["readinessProbe"]["httpGet"], {"port": 8080, "path": "/ready"})
        for port in (None, 0, 8080, 8443, 65536, True):
            with self.subTest(port=port), self.assertRaisesRegex(ValueError, "private dispatch port"):
                manifests.resources(req, self.data, {"gke": dict(gke, native_dispatch_port=port)})

    def test_native_api_hpa_on_first_deploy_upgrade_and_rollback(self):
        stacks = {"gke": dict(namespace="ultra", project=self.project, region="us-east5",
                              native_dispatch_port=50052)}
        req = dict(component="api", environment="ultra", action="deploy")
        for action, options in (("preview", {}), ("deploy", {"bootstrap": True}),
                                ("deploy", {}), ("rollback", {})):
            docs = manifests.resources(dict(req, action=action, options=options), self.data, stacks)
            self.assertNotIn("replicas", docs[-1]["spec"])
            [policy] = [r["spec"] for r in docs if r["kind"] == "HorizontalPodAutoscaler"]
            self.assertEqual(policy["scaleTargetRef"], dict(apiVersion="apps/v1", kind="Deployment", name="api"))
            self.assertEqual((policy["minReplicas"], policy["maxReplicas"]), (3, 4))
            self.assertEqual(policy["metrics"][0]["resource"], {
                "name": "cpu", "target": {"type": "Utilization", "averageUtilization": 80}})
        fixed = manifests.resources(dict(req, options={"replicas": 3}), self.data, stacks)
        self.assertEqual(fixed[-1]["spec"]["replicas"], 3)
        self.assertNotIn("HorizontalPodAutoscaler", [o["kind"] for o in fixed])
        custom = manifests.resources(dict(req, options={"hpa": {"min": 4, "max": 6}}), self.data, stacks)
        self.assertEqual(custom[-2]["spec"]["minReplicas"], 4)
        self.assertEqual(custom[-2]["spec"]["maxReplicas"], 6)

    def test_native_api_waits_for_active_hpa_and_ready_replicas(self):
        req = dict(component="api", environment="ultra", action="deploy", options={})
        gke = dict(namespace="ultra", project=self.project, region="us-east5", native_dispatch_port=50052)
        docs = manifests.resources(req, self.data, {"gke": gke})
        hpa, dep = docs[-2:]
        for obj in (dep, hpa):
            obj["metadata"].update(uid="uid", generation=1, resourceVersion="1")
        cluster = MagicMock(ns="ultra", env="ultra")
        cluster.get.return_value = dep
        policy = deepcopy(hpa["spec"])

        def observe(count, active=True, ready=True):
            dep["spec"]["replicas"] = count
            dep["status"] = dict(observedGeneration=1, replicas=count, readyReplicas=count if ready else 0,
                                 updatedReplicas=count, availableReplicas=count if ready else 0)
            hpa["status"] = dict(observedGeneration=1, conditions=[
                dict(type="ScalingActive", status=str(active))])
            cluster.kube.return_value = json.dumps(dict(items=[hpa]))

        observe(1)
        steps = iter([(3, False), (3, True, False), (4, True)])
        with patch.object(components.time, "sleep", side_effect=lambda _: observe(*next(steps))) as sleep:
            self.assertIs(components.wait_api_hpa(cluster, policy), dep)
            self.assertEqual(sleep.call_count, 3)
        hpa["spec"]["maxReplicas"] = 5
        observe(4)
        with self.assertRaisesRegex(RuntimeError, "HPA policy mismatch"):
            components.wait_api_hpa(cluster, policy)

    def test_gke_hpa_without_generations_requires_stable_identity_and_cpu_evidence(self):
        req = dict(component="api", environment="ultra", action="deploy", options={})
        gke = dict(namespace="ultra", project=self.project, region="us-east5", native_dispatch_port=50052)
        hpa, dep = manifests.resources(req, self.data, {"gke": gke})[-2:]
        dep["metadata"].update(uid="dep", generation=7, resourceVersion="1")
        dep["spec"]["replicas"] = 3
        dep["status"] = dict(observedGeneration=7, replicas=3, readyReplicas=3,
                             updatedReplicas=3, availableReplicas=3)
        hpa["metadata"].update(uid="hpa", resourceVersion="2")
        cpu = dict(type="Resource", resource=dict(name="cpu", current=dict(averageUtilization=0)))
        hpa["status"] = dict(currentReplicas=3, desiredReplicas=3, currentMetrics=[cpu],
                             conditions=[dict(type=k, status="True") for k in ("ScalingActive", "AbleToScale")])
        cluster = MagicMock(ns="ultra", env="ultra")
        cluster.get.return_value = dep
        def page(item):
            return json.dumps(dict(items=[item]))

        cluster.kube.return_value = page(hpa)
        self.assertIs(components.wait_api_hpa(cluster, hpa["spec"]), dep)
        self.assertEqual(cluster.kube.call_count, 2)
        for change in (dict(observedGeneration=1), dict(observedGeneration=None),
                       dict(currentMetrics=[]), dict(desiredReplicas=4), dict(currentReplicas=2),
                       dict(conditions=hpa["status"]["conditions"][:1]),
                       dict(currentMetrics=[dict(type="Resource", resource=dict(name="memory"))])):
            with self.subTest(change=change):
                bad = deepcopy(hpa)
                bad["status"].update(change)
                cluster.kube.return_value = page(bad)
                self.assertFalse(k8s_ops._read(cluster, "api")[0]["hpa"]["active"])
        for key, value in (("uid", "replacement"), ("generation", 8)):
            bad = deepcopy(hpa)
            bad["metadata"][key] = value
            cluster.kube.side_effect = [page(hpa), page(bad)]
            with self.assertRaisesRegex(ValueError, "changed during"):
                k8s_ops._read(cluster, "api")
        altered = deepcopy(hpa)
        altered["spec"]["behavior"] = {"scaleUp": {"selectPolicy": "Disabled"}}
        cluster.kube.side_effect = [page(altered)] * 2
        with self.assertRaisesRegex(RuntimeError, "policy mismatch"):
            components.wait_api_hpa(cluster, hpa["spec"])
        dep["metadata"].pop("generation")
        with self.assertRaisesRegex(ValueError, "generation"):
            k8s_ops._read(cluster, "api")

    def test_native_mac_delivery_is_explicit_and_separate_from_mock(self):
        req = dict(component="autoscaler", environment="ultra", action="deploy",
                   options=dict(native_delivery="mac"))
        stacks = {"gke": dict(namespace="ultra", project=self.project)}
        docs = manifests.resources(req, self.data, stacks)
        entries = docs[-1]["spec"]["template"]["spec"]["containers"][0]["env"]
        self.assertIn(dict(name="CP_ULTRA_NATIVE_DELIVERY", value="mac"), entries)
        self.assertNotIn("CP_ULTRA_MAC_DELIVERY", {e["name"] for e in entries})
        for other in (dict(component="api"), dict(environment="dev"), dict(options=dict(native_delivery=True))):
            with self.assertRaises(ValueError):
                manifests.resources({**req, **other}, self.data, stacks)
        with self.assertRaises(ValueError):
            manifests.resources(req, dict(self.data, mock_environment="ultra"), stacks)

    def test_native_ca_and_direct_execution(self):
        req = dict(component="autoscaler", environment="ultra", action="deploy", options={})
        docs = manifests.resources(req, self.data, {"gke": dict(namespace="ultra", project=self.project)})
        pod = docs[-1]["spec"]["template"]["spec"]
        self.assertEqual(pod["serviceAccountName"], "autoscaler-next")
        values = {v["name"]: v.get("value") for v in pod["containers"][0]["env"]}
        self.assertEqual(values["CP_RELEASE_CHANNEL"], "release")
        self.assertNotIn("CP_ULTRA_MAC_DELIVERY", values)
        self.assertEqual(values["CP_API_CA_FILE"], "/etc/boxlite/ultra/ca.crt")
        self.assertIn("ultra-api-ca", [v["secret"]["secretName"] for v in pod["volumes"] if "secret" in v])
        self.assertNotIn("CP_RUNNER_ISSUER", values)

    def test_native_issuer_has_separate_https_keys_and_excludes_the_api(self):
        gke = dict(namespace="ultra", project=self.project, region="us-east5", native_dispatch_port=50052,
                   runner_issuer="https://autoscaler.ultra.internal:8443")
        req = dict(component="autoscaler", environment="ultra", action="deploy", options={})
        docs = manifests.resources(req, self.data, {"gke": gke})
        pod = docs[-1]["spec"]["template"]["spec"]
        [scaler] = pod["containers"]
        self.assertIn(dict(name="CP_RUNNER_ISSUER", value="1"), scaler["env"])
        self.assertIn(dict(name="issuer", containerPort=8443), scaler["ports"])
        sources = {v["name"]: v["secret"] for v in pod["volumes"] if "secret" in v}
        self.assertEqual(sources["issuer"]["secretName"], "ultra-runner-issuer")
        self.assertEqual(sources["issuer-tls"]["secretName"], "ultra-autoscaler-tls")
        self.assertTrue(all(v["readOnly"] for v in scaler["volumeMounts"]))
        self.assertNotIn("ultra-runner-issuer", json.dumps(manifests.resources(
            dict(req, component="api"), self.data, {"gke": gke})))
        with self.assertRaisesRegex(ValueError, "issuer endpoint"):
            manifests.resources(req, self.data, {"gke": dict(gke, runner_issuer="https://wrong.invalid")})

    def test_private_service_rejects_foreign_selector_and_closes_on_failure(self):
        labels = {"app": "autoscaler", "boxlite-pool": "next", "boxlite-stage": "ultra",
                  "boxlite-channel": "release"}
        svc = dict(metadata=dict(name="autoscaler-next", namespace="ultra", labels=labels),
                   spec=dict(selector=dict(labels), ports=[dict(port=8081, targetPort=8081)]))
        with patch("subprocess.check_output") as read, patch("subprocess.Popen") as start, \
                patch.object(private_link, "select", return_value=([1], [], [])):
            proc = start.return_value.__enter__.return_value
            proc.stdout = io.BytesIO(b"Forwarding from 127.0.0.1:32000 -> 8081\n")
            proc.poll.return_value = None
            read.return_value = json.dumps(svc)
            with self.assertRaises(TimeoutError), private_link.cluster_port("autoscaler-next") as (_, port):
                self.assertEqual(port, 32000)
                raise TimeoutError
            proc.terminate.assert_called_once()
            svc["spec"]["selector"]["boxlite-channel"] = "mock"
            read.return_value = json.dumps(svc)
            with self.assertRaises(ValueError), private_link.cluster_port("autoscaler-next"):
                self.fail()
            start.assert_called_once()

    def test_scaler_uses_only_the_required_role_and_verified_client(self):
        path = self.tmp / "cp-scaler"
        path.write_bytes(b"tested")
        os.environ.update(CP_LOCAL_SCALER=str(path), CP_LOCAL_SCALER_HASH=candidate.digest(path))
        with patch.object(private_link, "cluster_port", side_effect=lambda _: nullcontext(("127.0.0.1", 32001))), \
                patch("subprocess.check_output", return_value=b"{}") as execute:
            for command, role in (("status", "READ"), ("set-stable", "RELEASE"), ("scale", "OPS")):
                secret = role * 10
                os.environ[f"CP_SCALER_{role}_TOKEN"] = secret
                self.client.scaler(command)
                self.assertEqual(execute.call_args.kwargs["env"],
                                 dict(CP_SCALER_TOKEN=secret, CP_SCALER_URL="http://127.0.0.1:32001"))
                self.assertNotIn(secret, str(execute.call_args.args))
            path.write_bytes(b"changed")
            with self.assertRaises(Blocked):
                self.client.scaler("status")
            self.assertEqual(execute.call_count, 3)

    def test_bind_is_not_exempt_from_bootstrap_identity_check(self):
        ctx = MagicMock()
        req = dict(component="runner", action="bind", options={})
        with patch("release.lifecycle.managed_ticket", side_effect=ValueError("wrong candidate")):
            with self.assertRaisesRegex(ValueError, "wrong candidate"):
                engine._ticket(ctx, req)
