"""Provider-independent verification for N5.4 and N5.5."""
from collections import Counter
import copy
import hashlib
from itertools import product
import json
from pathlib import Path
from unittest import TestCase
from unittest.mock import Mock, patch

from jobs import components, migrate, regions
from kubernetes import manifests
from release.candidate import snapshots

HERE = Path(__file__).resolve().parents[1]
EXAMPLE = HERE / "jobs/mstage.example.json"


def stacks(env):
    values = {
        "gke": dict(namespace="cp-" + env, cluster="cp-" + env, api=f"https://api.{env}.internal:8443",
                    envoy=f"redis://envoy.{env}.internal:6379"),
        "network": dict(network="net-" + env, subnet="sn-" + env),
        "observability": dict(otlp=f"http://otel.{env}.internal:4318", retention_days=7),
        "runner-infra": dict(template="next-template", template_version="v1", bucket="test-bucket"),
        "alloydb": dict(database_ip="10.2.0.5", database_port=5432),
        "valkey": dict(valkey_host="10.0.0.6", valkey_port=6379),
    }
    return {k: dict(module=k, project="example-next", region="us-east5", environment=env, **v)
            for k, v in values.items()}


def request(component, action="deploy", **options):
    return dict(component=component, action=action, environment="dev", options=options)


def candidate():
    configs, checksums = snapshots()
    return dict(configs=configs, images={k: f"registry/{k}@sha256:" + "a"*64 for k in configs},
                migrations=checksums, runner_next=dict(template_version="v1"))


class Cache:
    def __init__(self):
        self.directory = None
        self.maps = {}

    def config(self, name, raw, immutable):
        original = self.maps.get(name)
        if immutable and original and raw != original:
            raise ValueError("immutable config collision")
        self.maps[name] = raw

    def redis(self, action, *args):
        if action == "HMGET":
            return self.directory
        script, count, key, expected, meta, region, area = args
        if count != "1" or key != "bl:v1:dev:regions" or region != "us-east5":
            raise AssertionError("wrong CAS scope")
        old = json.loads(self.directory[0])["config_version"] if self.directory else 0
        if self.directory == [meta, area]:
            return 0
        if old != int(expected):
            return -1
        self.directory = [meta, area]
        return 1

    def get(self, kind, name):
        return dict(immutable=True, data={"pool.json": self.maps[name]})

    def check_images(self, runner, settings):
        if runner["template_version"] != settings["gcp"]["template_version"]:
            raise AssertionError("wrong template")

    def version(self, version, services):
        return dict.fromkeys(services, str(version))


class Configuration(TestCase):
    def setUp(self):
        self.stage = json.loads(EXAMPLE.read_bytes())["stages"]["dev"]["deploy"]
        self.stacks = stacks("dev")
        self.pool = self.stage["autoscaler"]["pools"]["next"]

    def compile(self, v=1):
        return regions.compile_pool("dev", self.stage, self.stacks, v)

    def test_reject_scope_template_and_idle_danger(self):
        for field in ("api", "envoy"):
            source = self.stacks["gke"]
            for endpoint in ("https://api.prod.internal:8443", "redis://10.0.0.1:6379", ""):
                with self.subTest(field=field, endpoint=endpoint), patch.dict(source, {field: endpoint}):
                    with self.assertRaises(ValueError):
                        self.compile()
        self.stacks["runner-infra"]["template_version"] = "v2"
        with self.assertRaises(ValueError):
            self.compile()
        self.stacks = stacks("dev")
        self.pool["enabled"] = True
        self.pool["mode"] = "auto"
        with self.assertRaises(ValueError):
            self.compile()

    def test_all_stages_and_separate_rollout(self):
        for env, stage in json.loads(EXAMPLE.read_bytes())["stages"].items():
            deployment = stage["deploy"]
            settings = regions.compile_pool(env, deployment, stacks(env), 99)
            self.assertEqual(settings["mode"], "observe")
            self.assertEqual(settings["gcp"]["environment"], env)
            self.assertEqual(settings["gcp"]["endpoints"]["otlp"], f"http://otel.{env}.internal:4318")
            self.assertEqual(settings["gcp"]["storage"]["iops"], 3600)
            self.assertEqual(regions.rollout(deployment["runnerRollout"])["canaryInstances"], 1)
        self.stage["runnerRollout"]["zoneConcurrencyPercent"] = 101
        with self.assertRaises(RuntimeError):
            regions.rollout(self.stage["runnerRollout"])
        self.assertEqual(self.compile()["pool"]["config_version"], 1)

    def test_version_mismatch_rejected_before_writing_snapshot_or_directory(self):
        for invalid in (1, 3, True, "2"):
            cache = Cache()
            settings = self.compile(2)
            settings["gcp"]["config_version"] = invalid
            with self.assertRaises(ValueError):
                regions.publish(settings, 1, cache)
            self.assertFalse(cache.maps)
            self.assertIsNone(cache.directory)

    def test_same_version_conflict_and_rollback_use_higher_number(self):
        cache = Cache()
        v1 = self.compile()
        self.assertEqual(regions.publish(v1, 0, cache), 1)
        self.assertEqual(regions.publish(v1, 0, cache), 1)
        self.pool["maxInstances"] = 90
        with self.assertRaises(ValueError):
            regions.publish(self.compile(), 0, cache)
        self.pool["regions"][0]["policyVersion"] = 3
        regions.publish(self.compile(2), 1, cache)
        with self.assertRaises(ValueError):
            regions.publish(self.compile(3), 1, cache)
        self.assertEqual(cache.maps["cp-pool"], cache.maps["cp-pool-v2"])
        with patch.object(components, "Cluster", return_value=cache):
            result = components.run(request("regions", "rollback", config_version=4,
                                            expected_version=2, previous_version=1),
                                    candidate(), self.stacks)
        self.assertEqual(result["loaded"], {"api": "4", "autoscaler": "4"})
        restored = json.loads(cache.maps["cp-pool"])
        self.assertEqual(restored["pool"]["max_instances"], 100)
        self.assertEqual(restored["gcp"]["config_version"], 4)
        self.assertEqual(restored["pool"]["regions"][0]["policy_version"], 4)
        self.assertEqual(json.loads(cache.directory[0])["config_version"], 4)

    def test_cross_environment_or_changed_disk_combination(self):
        self.stacks["network"]["environment"] = "stage"
        with self.assertRaises(ValueError):
            components.run(request("regions", "preview"), candidate(), self.stacks)
        self.stacks = stacks("dev")
        self.pool["regions"][0]["storage"]["dataDisk"]["iops"] += 1
        with self.assertRaises(ValueError):
            self.compile()

    def test_database_migrations_pinned_before_execution(self):
        data = candidate()
        paths = sorted((HERE.parent / "migrations").glob("*.sql"))
        self.assertIn("0005_runner_certificate.sql", data["migrations"])
        self.assertEqual(data["migrations"], {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                                              for path in paths})
        sql = migrate.script(data, "dev", "us-east5")
        self.assert_migration_order(sql, paths, data["migrations"], "dev")

    def assert_migration_order(self, sql, paths, pins, env):
        self.assertLess(sql.index("BEGIN;"), sql.index("pg_advisory_xact_lock"))
        self.assertLess(sql.index("pg_advisory_xact_lock"), sql.index("CREATE TABLE"))
        start = sql.index("CREATE TABLE")
        for path in paths:
            body = sql.index(path.read_bytes().decode(), start)
            digest = pins[path.name]
            start = sql.index(f"INSERT INTO cp_migrations(name,sha256) VALUES ('{path.name}','{digest}')", body)
        init = sql.index(f"cp_init_next_pool('{env}', 'us-east5')")
        self.assertLess(start, init)
        readback = sql.index("SELECT name,sha256 FROM cp_migrations ORDER BY name;", init)
        self.assertLess(readback, sql.rindex("COMMIT;"))
        self.assertTrue(sql.rstrip().endswith("COMMIT;"))

    def test_migration_set_and_digest_must_match_before_apply(self):
        data = candidate()
        all_files = data["migrations"]
        missing = all_files.copy()
        cert = missing.pop("0005_runner_certificate.sql")
        extra = {"9999_extra.sql": cert}
        for case, files, reason in (
                ("missing", missing, "unexpected migration file set"),
                ("extra", all_files | extra, "unexpected migration file set"),
                ("renamed", missing | extra, "unexpected migration file set"),
                ("changed", all_files | {"0002_scaler.sql": "b" * 64}, "migration digest mismatch"),
                ("last", all_files | {max(all_files): "0" * 64}, "migration digest mismatch")):
            with self.subTest(case=case), patch.object(migrate, "apply") as apply:
                with self.assertRaisesRegex(ValueError, reason):
                    components.run(request("migrate"), dict(data, migrations=files), self.stacks)
                apply.assert_not_called()

    def test_native_migrations_include_certificate_schema_in_both_issuer_configurations(self):
        actual, expected = self.native_migration_matrix()
        self.assert_matrix(actual, expected)

    def test_native_migration_matrix_rejects_incomplete_coverage(self):
        actual, expected = self.native_migration_matrix()
        self.assert_matrix(actual, expected)
        removed, repeated = list(actual)[:2]
        missing = actual - Counter([removed])
        duplicate = Counter([repeated])
        for fault, counts in (("missing", missing), ("duplicate", actual + duplicate),
                              ("balanced", missing + duplicate), ("empty", Counter()),
                              ("no off", Counter({k: n for k, n in actual.items() if k[0]})),
                              ("no on", Counter({k: n for k, n in actual.items() if not k[0]}))):
            with self.subTest(fault=fault), self.assertRaises(AssertionError):
                self.assert_matrix(counts, expected)

    def assert_matrix(self, actual, expected):
        self.assertTrue(actual)
        self.assertTrue(actual == expected, "incomplete migration matrix")
        self.assertEqual(set(actual.values()), {1})
        count = len({name for _, _, name in expected if name is not None})
        for enabled in (False, True):
            self.assertEqual(sum(n for (flag, _, _), n in actual.items() if flag == enabled), 2 + 3 * count)
        self.assertEqual(sum(actual.values()), 4 + 6 * count)

    def native_migration_matrix(self):
        paths = sorted((HERE.parent / "migrations").glob("*.sql"))
        pins = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in paths}
        self.assertTrue(pins)
        # Pin the ordered filenames of the four baseline migrations, including the final LF.
        baseline = "".join(name + "\n" for name in sorted(pins)[:4])
        self.assertEqual(hashlib.sha256(baseline.encode()).hexdigest(),
                         "b396bf7d02e5bd286de75b53b9ef0d1f38333effbdb32c5e615cb9db87374842")
        self.assertTrue({"0005_box_names.sql", "0005_runner_certificate.sql", "0006_creation_outcome.sql",
                         "0007_box_op_seq.sql"} <= pins.keys())
        flags = (False, True)
        expected = Counter(product(flags, ("success", "extra"), [None]))
        expected.update(product(flags, ("missing", "renamed", "digest"), sorted(pins)))
        actual, complete = Counter(), {}
        extra = "9999_extra.sql"
        self.assertNotIn(extra, pins)
        for enabled in (False, True):
            cases = [("success", None), ("extra", None)]
            for name in candidate()["migrations"]:
                cases.extend([("missing", name), ("renamed", name), ("digest", name)])
            for case, name in cases:
                with self.subTest(issuer=enabled, case=case, file=name), patch.object(migrate, "apply") as apply:
                    data = candidate()
                    files = data["migrations"]
                    self.assertTrue(files == pins, "candidate does not match migration files")
                    inputs = stacks("ultra")
                    for stack in inputs.values():
                        stack["project"] = "example-ultra"
                    inputs["gke"].update(namespace="ultra", cluster="ultra", native_dispatch_port=50052)
                    if enabled:
                        inputs["gke"]["runner_issuer"] = "https://autoscaler.ultra.internal:8443"
                    req = dict(request("migrate"), environment="ultra")
                    docs = manifests.resources(dict(req, component="autoscaler"), data, inputs)
                    spec = docs[-1]["spec"]
                    self.assertEqual(spec["replicas"], 2)
                    [scaler] = spec["template"]["spec"]["containers"]
                    env = [v for v in scaler["env"] if v["name"] == "CP_RUNNER_ISSUER"]
                    self.assertEqual(env, [dict(name="CP_RUNNER_ISSUER", value="1")] if enabled else [])
                    if case == "success":
                        sql = migrate.script(data, "ultra", "us-east5")
                        self.assert_migration_order(sql, paths, pins, "ultra")
                        components.run(req, data, inputs)
                        apply.assert_called_once_with(sql, inputs["alloydb"], pins)
                        complete[bool(env)] = files.copy()
                    else:
                        if case == "missing":
                            del files[name]
                        elif case == "extra":
                            files[extra] = pins[paths[0].name]
                        elif case == "renamed":
                            files[extra] = files.pop(name)
                            self.assertEqual(files[extra], pins[name])
                        else:
                            files[name] = ("1" if files[name][0] == "0" else "0") + files[name][1:]
                        self.assertEqual(pins.keys() - files.keys(), {name} if case in ("missing", "renamed") else set())
                        self.assertEqual(files.keys() - pins.keys(), {extra} if case in ("extra", "renamed") else set())
                        changed = {k for k in files.keys() & pins.keys() if files[k] != pins[k]}
                        self.assertEqual(changed, {name} if case == "digest" else set())
                        reason = "migration digest mismatch" if case == "digest" else "unexpected migration file set"
                        with self.assertRaisesRegex(ValueError, reason):
                            components.run(req, data, inputs)
                        apply.assert_not_called()
                    actual[bool(env), case, name] += 1
        self.assertEqual(complete[False], complete[True])
        return actual, expected


class Services(TestCase):
    def test_hpa_and_fixed_replicas_are_mutually_exclusive(self):
        args = request("api", "preview", hpa=dict(min=2, max=8))
        docs = components.run(args, candidate(), stacks("dev"))["resources"]
        self.assertNotIn("replicas", docs[-1]["spec"])
        self.assertEqual(docs[-1]["spec"]["strategy"]["rollingUpdate"], {"maxSurge": "25%", "maxUnavailable": 0})
        self.assertEqual(docs[-2]["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"], 80)
        fixed = manifests.resources(request("api", replicas=7), candidate(), stacks("dev"))
        self.assertEqual(fixed[-1]["spec"]["replicas"], 7)
        self.assertNotIn("HorizontalPodAutoscaler", [o["kind"] for o in fixed])

    def test_deploy_and_rollback_only_selected_service(self):
        for service in manifests.PORT:
            data = candidate()
            with (self.subTest(service=service), patch.object(components, "Cluster") as factory,
                  patch.object(components.telemetry, "probe") as probe):
                cluster = factory.return_value
                prior = manifests.resources(request(service), data, stacks("dev"))[-1]
                prior["metadata"]["generation"] = 1
                prior["status"] = {"availableReplicas": 2}
                current = copy.deepcopy(prior)
                def get(kind, name):
                    if kind == "ConfigMap":
                        return {"data": {"pool.json": '{"pool":{"config_version":1}}'}}
                    return current if kind == "Deployment" else None
                cluster.get.side_effect = get
                def apply(obj):
                    self.assertEqual(obj["metadata"]["labels"]["app"], service)
                    if obj["kind"] == "Deployment":
                        current.update(spec=obj["spec"])
                cluster.apply.side_effect = apply
                changed = copy.deepcopy(data)
                changed["images"][service] = f"registry/{service}@sha256:" + "b"*64
                result = components.run(request(service), changed, stacks("dev"))
                self.assertEqual(result["previous_image"], data["images"][service])
                self.assertEqual(result["image"], changed["images"][service])
                restored = components.run(request(service, "rollback"), data, stacks("dev"))
                self.assertEqual(restored["image"], data["images"][service])
                self.assertEqual(cluster.probe_cache.call_count, 2 if service == "envoy" else 0)
                self.assertEqual(probe.call_count, 2 if service == "otel-collector" else 0)
                spec = current["spec"]["template"]["spec"]
                self.assertIn("readinessProbe", spec["containers"][0])
                if service == "otel-collector":
                    self.assertIn({"name": "CLICKHOUSE_TTL", "value": "168h"}, spec["containers"][0]["env"])
                if service == "hyperdx":
                    self.assertIn("exec", spec["containers"][0]["readinessProbe"])
                if service == "autoscaler":
                    self.assertEqual(current["spec"]["replicas"], 2)
                    self.assertIn("CP_SCALER_PEERS", [e["name"] for e in spec["containers"][0]["env"]])
                data["configs"][service] = "bad"
                with self.assertRaises(ValueError):
                    components.run(request(service), data, stacks("dev"))

    def test_envoy_probes_both_entries_and_detects_wrong_read(self):
        cluster = components.Cluster(stacks("dev")["gke"])
        records = {}
        endpoints = []
        def redis(action, *args, origin):
            endpoints.append(origin)
            if action == "SET":
                records[args[0]] = args[1]
                return "OK"
            return records[args[-1]]
        with patch.object(cluster, "redis", side_effect=redis):
            cluster.probe_cache()
        service = "redis://envoy.cp-dev.svc:6379"
        internal = "redis://envoy.dev.internal:6379"
        self.assertEqual(endpoints, [service, internal, internal, service])
        with patch.object(cluster, "redis", side_effect=["OK", "missing"]):
            with self.assertRaises(RuntimeError):
                cluster.probe_cache()

    def test_probe_requires_all_signals_and_no_partial_rejection(self):
        with patch.object(components.telemetry, "HTTPConnection") as connect:
            connection = connect.return_value
            response = connection.getresponse.return_value
            response.status = 200
            response.read.return_value = b"{}"
            probe = components.telemetry.probe("http://otel.dev.internal:4318", "dev", "image")
            calls = connection.request.call_args_list
            self.assertEqual([c.args[1] for c in calls], ["/v1/logs", "/v1/traces", "/v1/metrics"])
            for call in calls[:2]:
                self.assertIn(probe["trace_id"], call.kwargs["body"])
            self.assertEqual(connection.close.call_count, 3)
            for i, rejected in enumerate(("rejectedLogRecords", "rejectedSpans", "rejectedDataPoints")):
                for partial in (False, True):
                    with self.subTest(signal=rejected, partial=partial):
                        connection.reset_mock()
                        bad = Mock(status=200 if partial else 503)
                        bad.read.return_value = json.dumps({"partialSuccess": {rejected: "1"}}).encode()
                        connection.getresponse.side_effect = [response] * i + [bad]
                        reason = "partially rejected" if partial else "probe failed"
                        with self.assertRaisesRegex(RuntimeError, reason):
                            components.telemetry.probe("http://otel.dev.internal:4318", "dev", "image")
                        self.assertEqual(connection.close.call_count, i + 1)
