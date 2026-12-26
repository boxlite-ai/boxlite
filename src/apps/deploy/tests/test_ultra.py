"""Exercise ultra with fake Stack responses and an in-process OS Config adapter."""
import copy
import json
import os
from pathlib import Path
import tempfile
from unittest import TestCase
from unittest.mock import Mock, patch

from ci import candidate as builder
from jobs import components, migrate, regions
from kubernetes import manifests
from release import candidate, checks, entry
from release.discovery import Blocked, discover
from release.osconfig import assignment_id
from test_components import stacks as peers
from test_rollout import disk_page, vm

EXAMPLE = Path(__file__).resolve().parents[1] / "jobs/mstage.ultra.example.json"
BUCKET = "ultra-mock-artifacts"
PROJECT = "example-ultra"


def stacks():
    data = peers("ultra")
    for row in data.values():
        row["project"] = PROJECT
    data["gke"].update(namespace="ultra", cluster="ultra")
    data["network"].update(network="ultra", subnet="ultra")
    data["runner-infra"].update(bucket=BUCKET, template="ultra-runner-v1")
    return data


def artifact(tag="mock-v1", char="a"):
    old = json.loads((candidate.APPS / "autoscaler/tests/fixtures/release-candidate.json").read_bytes())
    runner = old["runner_next"]
    runner["binary_digest"] = "sha256:" + char*64
    runner["package_uri"] = f"gs://{BUCKET}/releases/{tag}/runner-next.tar.gz"
    for role in ("system", "data"):
        runner[role + "_image"]["path"] = candidate.MOCK_DISK + role + "-" + tag
    ref = "example/image@sha256:" + char*64
    spec = dict(upstream_images={k: ref for k in ("envoy", "otel-collector", "hyperdx")},
                runner=old["runner"], runtime="v1", compatibility={"minimum": "v1"},
                bucket=BUCKET, mock_tag=tag)
    registry = f"us-east5-docker.pkg.dev/{PROJECT}/ultra-mock-images"
    programs = {k: f"{registry}/{k}@sha256:" + char*64 for k in ("api", "autoscaler")}
    raw, checksum = builder.compose(tag, char * 40, spec, {}, programs, runner, *candidate.snapshots(), "local")
    return candidate.parse(raw, tag, checksum), checksum


def node():
    data = vm(1)
    data = json.loads(json.dumps(data).replace("/projects/p/", "/projects/" + PROJECT + "/")
                      .replace("next-p1-0001", "ultra-next-p1-0001"))
    data["labels"]["boxlite-stage"] = "ultra"
    data["labels"]["boxlite-channel"] = "mock"
    return data


class Ultra(TestCase):
    @patch("infra.inspection.cluster")
    def test_batch_reads_exact_published_region_and_requires_nonempty_ready_pool(self, cluster):
        client = Mock(env="ultra", project=PROJECT, region="us-east5")
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        settings = regions.compile_pool("ultra", deploy, stacks(), 7)
        ops = cluster.return_value
        published = []

        def redis(command, *args):
            if command == "EVAL":
                meta, region, entry = args[-3:]
                self.assertEqual(region, client.region)
                published.extend([meta, entry])
                return 1
            self.assertEqual((command, *args), ("HMGET", "bl:v1:ultra:regions", "meta", client.region))
            return published

        ops.redis.side_effect = redis
        regions.publish(settings, 6, ops)
        ops.get.return_value = {"data": {"pool.json": ops.config.call_args.args[1]}}
        self.assertTrue(checks.probe("regions", client))
        published[1] = "{}"
        self.assertFalse(checks.probe("regions", client))
        for ready, count, expected in [(0, 0, False), (1, 2, False), (2, 2, True)]:
            client.scaler.return_value = dict(pool_id="ultra-us-east5-next", region=client.region,
                env=client.env, revision=2, verified=True, unresolved=False, pause_state="active",
                ready=ready, instances=count, inflight=0)
            self.assertIs(checks.probe("runner", client), expected)

    def test_dedicated_pool_settings_and_cap(self):
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        pool = deploy["autoscaler"]["pools"]["next"]
        cfg = regions.compile_pool("ultra", deploy, stacks(), 7)
        self.assertEqual(cfg["mode"], "observe")
        self.assertTrue(cfg["test_scale_in"])
        self.assertEqual(cfg["pool"]["max_instances"], 4)
        self.assertEqual(cfg["pool"]["regions"][0]["max_instances"], 4)
        self.assertEqual(cfg["gcp"]["pool_id"], "ultra-us-east5-next")
        for env in ("dev", "stage", "prod"):
            with self.assertRaises(ValueError):
                regions.compile_pool(env, deploy, peers(env), 7)
        regular = stacks()
        regular["runner-infra"]["bucket"] = "ultra-regular"
        with self.assertRaisesRegex(ValueError, "mock bucket"):
            regions.compile_pool("ultra", deploy, regular, 8)
        pool.pop("testScaleIn")
        self.assertFalse(regions.compile_pool("ultra", deploy, regular, 8)["test_scale_in"])
        self.assertFalse(regions.compile_pool("ultra", deploy, stacks(), 8)["test_scale_in"])
        pool["maxInstances"] = pool["regions"][0]["maxInstances"] = 5
        with self.assertRaisesRegex(ValueError, "4 hosts"):
            regions.compile_pool("ultra", deploy, stacks(), 9)

    def test_ultra_artifacts_never_cross_channels(self):
        mock, _ = artifact()
        self.assertTrue(candidate.check_channel(mock, "ultra", BUCKET))
        for env, bucket in (("stage", BUCKET), ("ultra", "ultra-real"), ("ultra", "ultra-mock-other")):
            with self.assertRaises(ValueError):
                candidate.check_channel(mock, env, bucket)
        for change in ("tag", "api", "system_image", "mock_environment"):
            data = copy.deepcopy(mock)
            if change == "tag":
                data["tag"] = "v1"
            elif change == "api":
                data["images"]["api"] = "other/api@sha256:" + "a"*64
            elif change == "mock_environment":
                del data[change]
            else:
                data["runner_next"][change]["path"] = "projects/p/global/images/runner"
            with self.assertRaises(ValueError):
                candidate.check_channel(data, "ultra", BUCKET)

    def test_ultra_service_scope_and_migration(self):
        mock, _ = artifact()
        self.assertIn("cp_init_next_pool('ultra'", migrate.script(mock, "ultra", "us-east5"))
        for component in manifests.PORT:
            req = dict(component=component, environment="ultra", options={"replicas": 1})
            docs = manifests.resources(req, mock, stacks())
            self.assertTrue(all(d["metadata"]["namespace"] == "ultra" for d in docs))
            self.assertTrue(all(d["metadata"]["labels"]["boxlite-stage"] == "ultra" for d in docs))
            if component == "autoscaler":
                pod = docs[-1]["spec"]["template"]["spec"]
                values = {e["name"]: e for e in pod["containers"][0]["env"]}
                self.assertEqual(pod["serviceAccountName"], "autoscaler-next")
                self.assertEqual(values["CP_WORKLOAD_ACCOUNT"]["valueFrom"]["fieldRef"]["fieldPath"],
                                 "spec.serviceAccountName")
                self.assertEqual(values["CP_RELEASE_CHANNEL"]["value"], "mock")
            if component == "api":
                pod = docs[-1]["spec"]["template"]["spec"]
                self.assertEqual(pod["containers"][1]["image"], mock["images"]["envoy"])
                self.assertEqual(docs[-1]["spec"]["strategy"]["type"], "Recreate")
            with self.assertRaises(ValueError):
                manifests.resources(dict(req, environment="stage"), mock, peers("stage"))
        with self.assertRaises(ValueError):
            components.scope("ultra", peers("stage"))

    def test_mock_never_overwrites_real_service(self):
        mock, _ = artifact()
        req = dict(component="api", action="deploy", environment="ultra", options={"replicas": 1})
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        cfg = regions.compile_pool("ultra", deploy, stacks(), 7)
        cluster = Mock()
        def get(kind, name):
            if name == "ultra-pool":
                return {"data": {"pool.json": json.dumps(cfg)}}
            if kind == "Service":
                return {"metadata": {"labels": {"boxlite-channel": "release"}}}
        cluster.get.side_effect = get
        with self.assertRaisesRegex(ValueError, "another channel"):
            components.deploy(req, mock, stacks(), cluster)
        cluster.apply.assert_not_called()

    def test_changed_environment_or_host_label_is_never_adopted(self):
        target = node()
        sibling = vm(2)
        sibling["labels"]["boxlite-stage"] = "stage"
        def get(path, **params):
            if path.endswith("/disks"):
                return disk_page([target])
            if path.endswith("/instances"):
                return dict(items=[target, sibling])
            return dict(zones=[target["zone"]])
        self.assertEqual(list(discover(get, PROJECT, "us-east5", "ultra")), ["1"])
        self.assertTrue(assignment_id("id", 1, "ultra").startswith("ultra-next-"))
        for change in ({"boxlite-channel": ""}, {"boxlite-host": "2"}, {"boxlite-stage": "dev"}, {"boxlite-pool": "old"}):
            with patch.dict(target["labels"], change), self.assertRaises(Blocked):
                discover(get, PROJECT, "us-east5", "ultra")

    def test_ultra_reads_only_declared_output_dependencies(self):
        mock, checksum = artifact()
        with tempfile.TemporaryDirectory() as work, patch("release.entry.candidate.download", return_value=(None, mock)), \
                patch("release.entry.infra.outputs", return_value={}) as read, patch("jobs.components.run"):
            for component in ("migrate", "envoy", "api", "regions"):
                req = dict(component=component, environment="ultra", action="preview",
                           tag=mock["tag"], sha256=checksum)
                entry.perform(req, Path(work), None)
                read.assert_called_with("ultra", entry.REQUIRED_STACKS[component])
        self.assertEqual(entry.REQUIRED_STACKS["migrate"], ("alloydb",))
        self.assertEqual(entry.REQUIRED_STACKS["envoy"], ("gke", "valkey"))
