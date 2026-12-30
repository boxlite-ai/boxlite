"""Only the live HPA may vary the count, and every readback must cover one stable cohort."""
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Barrier
from unittest import TestCase
from unittest.mock import Mock, patch

from jobs import components
from kubernetes import manifests
from release import targets
from test_ultra import PROJECT, artifact, stacks


class ReleaseReadback(TestCase):
    def setUp(self):
        self.services = stacks()
        self.services["gke"]["native_dispatch_port"] = 18084
        self.manifest, _ = artifact()
        self.manifest.pop("mock_environment")
        self.req = dict(component="api", environment="ultra", action="deploy", options={})
        self.docs = manifests.resources(self.req, self.manifest, self.services)
        self.hpa, self.dep = deepcopy(self.docs[-2:])
        for obj in (self.dep, self.hpa):
            obj["metadata"].update(uid=obj["kind"], generation=1, resourceVersion="1")
        self.hpa["status"] = dict(observedGeneration=1, conditions=[dict(type="ScalingActive", status="True")])
        self.client = Mock(env="ultra")
        self.cluster = components.Cluster(self.services["gke"])
        self.cluster.get = self.get
        self.cluster.kube = self.kube
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-artifacts"))
        self.enterContext(patch.object(components, "Cluster", return_value=self.cluster))
        self.enterContext(patch.object(targets.infra, "outputs", return_value=self.services))
        self.enterContext(patch.object(targets.dispatch, "perform", return_value=dict(resources=self.docs)))
        self.temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.scale(3)
        self.observations = 0
        self.probes = {}
        self.barrier = None
        self.replacing = False
        self.now = 0
        self.enterContext(patch.object(components, "time", Mock(monotonic=lambda: self.now, sleep=self.tick)))

    def scale(self, count):
        self.dep["metadata"]["generation"] += 1
        self.dep["spec"]["replicas"] = count
        self.dep["status"] = dict(replicas=count, observedGeneration=self.dep["metadata"]["generation"],
                                  updatedReplicas=count, readyReplicas=count, availableReplicas=count)
        self.hpa["status"].update(currentReplicas=count, desiredReplicas=count)
        self.pods = []
        for n in range(count):
            meta = deepcopy(self.dep["spec"]["template"]["metadata"])
            meta.update(name=f"api-{n}", uid=str(n), namespace="ultra")
            self.pods.append(dict(metadata=meta, status=dict(conditions=[dict(type="Ready", status="True")])))

    def get(self, kind, name):
        return deepcopy({"Deployment": self.dep, "HorizontalPodAutoscaler": self.hpa}.get(kind))

    def tick(self, delay):
        self.now += delay

    def kube(self, verb, kind, *args, timeout=None):
        self.assertEqual(verb, "get")
        if kind == "hpa":
            return json.dumps(dict(items=[self.hpa]))
        self.assertGreater(timeout, 0)
        self.assertLessEqual(timeout, min(8, 240 - self.now))
        if kind == "deployment":
            self.assertEqual(args[0], "api")
            return json.dumps(self.dep)
        if kind == "pods":
            self.observations += 1
            if self.replacing:
                self.pods[-1]["metadata"]["uid"] = "new-" + str(self.observations)
            return json.dumps(dict(items=self.pods))
        self.assertEqual(kind, "--raw")
        name = args[0].split("/pods/")[1].split(":")[0]
        if self.barrier:
            self.barrier.wait(timeout=3)
        result = self.probes.get(name, "7")
        if isinstance(result, Exception):
            raise result
        return result

    def facts(self):
        return targets._service(self.req, self.client, self.temp)

    def test_scale_in_both_directions_keeps_plan_only_for_healthy_policy(self):
        facts = self.facts()
        self.scale(4)
        self.assertEqual(self.facts(), facts)
        self.scale(3)
        self.assertEqual(self.facts(), facts)
        self.dep["spec"]["template"]["metadata"]["annotations"]["unexpected"] = "drift"
        self.assertNotEqual(self.facts(), facts)
        self.dep["spec"]["template"]["metadata"]["annotations"].pop("unexpected")
        self.hpa["metadata"]["uid"] = "new-owner"
        self.assertNotEqual(self.facts(), facts)

    def test_real_policy_drift_or_unready_replicas_block(self):
        for obj, change in ((self.hpa["spec"], dict(maxReplicas=10)), (self.dep["status"], dict(readyReplicas=2)),
                            (self.hpa["status"], dict(desiredReplicas=4)),
                            (self.hpa["status"], dict(observedGeneration=0))):
            with self.subTest(change), patch.dict(obj, change), self.assertRaises(ValueError):
                self.facts()
        self.scale(5)
        with self.assertRaises(ValueError):
            self.facts()

    def test_all_replicas_probed_concurrently_and_relisted(self):
        self.barrier = Barrier(3)
        self.assertEqual(self.cluster.version(7, ["api"]), {f"api-{i}": "7" for i in range(3)})
        self.assertEqual(self.observations, 2)

    def test_partial_version_timeout_or_replacement_never_succeeds(self):
        for result in ("6", subprocess.TimeoutExpired("kubectl", 8), "7"):
            self.now = 0
            self.probes["api-2"] = result
            self.replacing = result == "7"
            with self.subTest(result=result), self.assertRaises(TimeoutError):
                self.cluster.version(7, ["api"])
            self.assertEqual(self.now, 240)

    def test_missing_and_unready_pods_cannot_pass(self):
        self.pods[-1]["status"]["conditions"][0]["status"] = "False"
        with self.assertRaises(TimeoutError):
            self.cluster.version(7, ["api"])
        self.now = 0
        self.pods.pop()
        with self.assertRaises(TimeoutError):
            self.cluster.version(7, ["api"])
