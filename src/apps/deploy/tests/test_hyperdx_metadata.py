"""The native HyperDX connects only through its own Secret and private endpoint."""
import json
from unittest import TestCase

from kubernetes import manifests
from release import candidate
from test_components import stacks, request


class HyperdxMetadata(TestCase):
    def resources(self, environment, mock=False):
        artifact = dict(configs=candidate.snapshots()[0],
                        images={"hyperdx": "example.invalid/hyperdx@sha256:" + "1"*64})
        if mock:
            artifact["mock_environment"] = environment
        outputs = stacks(environment)
        if environment == "ultra":
            outputs["gke"]["project"] = candidate.ULTRA_PROJECT
        req = dict(request("hyperdx"), environment=environment)
        return manifests.resources(req, artifact, outputs)

    def test_private_database_and_all_metric_tables(self):
        docs = self.resources("ultra")
        deployment = docs[-1]
        template = deployment["spec"]["template"]
        self.assertEqual(template["metadata"]["labels"], {
            "app": "hyperdx", "boxlite-pool": "next", "boxlite-channel": "release", "boxlite-stage": "ultra"})
        self.assertFalse(template["spec"]["automountServiceAccountToken"])
        [app] = template["spec"]["containers"]
        self.assertNotIn("envFrom", app)
        env = {v["name"]: v for v in app["env"]}
        for key in ("MONGO_URI", "EXPRESS_SESSION_SECRET", "TOKEN_ENCRYPTION_KEY"):
            self.assertEqual(env[key]["valueFrom"]["secretKeyRef"], {"name": "cp-hyperdx", "key": key})
        self.assertNotIn("mongodb://", json.dumps(docs))
        self.assertNotIn("MONGO_INITDB_ROOT_PASSWORD", json.dumps(docs))
        [config] = [doc for doc in docs if doc["kind"] == "ConfigMap"]
        sources = json.loads(env["DEFAULT_SOURCES"]["value"])
        self.assertEqual(sources, json.loads(config["data"]["settings.json"])["DEFAULT_SOURCES"])
        logs, traces, metrics = sources
        self.assertEqual([s["kind"] for s in sources], ["log", "trace", "metric"])
        self.assertEqual(metrics["from"], {"databaseName": "otel", "tableName": ""})
        self.assertEqual(metrics["timestampValueExpression"], "TimeUnix")
        self.assertEqual(metrics["metricTables"], {
            "gauge": "otel_metrics_gauge", "histogram": "otel_metrics_histogram",
            "sum": "otel_metrics_sum", "summary": "otel_metrics_summary",
            "exponential histogram": "otel_metrics_exponential_histogram"})
        self.assertEqual(metrics["logSourceId"], logs["name"])
        for src in logs, traces:
            self.assertEqual(src["metricSourceId"], metrics["name"])
        probe = app["readinessProbe"]["exec"]["command"][-1]
        self.assertIn("127.0.0.1:8000/health", probe)
        self.assertIn("system.tables", probe)

    def test_other_environments_and_rehearsal_do_not_use_native_metadata(self):
        for env in ("dev", "stage", "prod", "ultra"):
            with self.subTest(env=env):
                docs = self.resources(env, mock=env == "ultra")
                pod = docs[-1]["spec"]["template"]
                self.assertNotIn("boxlite-channel", pod["metadata"]["labels"])
                [app] = pod["spec"]["containers"]
                self.assertEqual(app["envFrom"], [{"secretRef": {"name": "cp-hyperdx"}}])
                values = {e["name"]: e.get("value") for e in app["env"]}
                self.assertNotIn("MONGO_URI", values)
                self.assertEqual([s["kind"] for s in json.loads(values["DEFAULT_SOURCES"])], ["log", "trace"])
