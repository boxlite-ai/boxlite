"""Exercise trusted infrastructure adapters without GCP or production credentials."""
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch
import uuid

from infra import inspection, isolation
from jobs import infra_ops as ops
from release.runner_clients import Clients

ENV = dict(CP_ENVIRONMENT="ultra", CP_REGION="us-east5", CP_PULUMI_ORG="org",
           CP_GCP_PROJECT=isolation.PROJECT, CP_INFRA_IDENTITY="ultra-infra" + isolation.DOMAIN)
PREFIX = f"projects/{isolation.PROJECT}/locations/us-east5"
DB = PREFIX + "/clusters/ultra/instances/ultra-primary"
CACHE = PREFIX + "/instances/ultra-valkey"
OP = PREFIX + "/operations/managed-1"


def topology(name):
    return dict(resource=DB, uid="instance", healthy=True, ha=True,
                writer=name, standby=["secondary" if name == "primary" else "primary"])


def operation(target, done=True):
    return dict(name=OP, metadata=dict(target=target), done=done, response={})


class Actions(TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.enterContext(patch.dict(os.environ, dict(ENV, CP_STATE_ROOT=tmp.name)))
        release = str(uuid.uuid4())
        (Path(tmp.name) / "ultra" / release).mkdir(parents=True)
        self.req = dict(environment="ultra", component="alloydb", action="failover",
                        options={}, release_id=release, request_id=str(uuid.uuid4()))
        self.client = Clients("ultra", isolation.PROJECT, "us-east5", release)
        self.client.token = Mock(return_value="test")
        self.api = self.enterContext(patch("release.runner_clients.request"))
        self.data = self.enterContext(patch("infra.inspection.stack", return_value={}))
        self.live = self.enterContext(patch("infra.inspection.health"))
        self.sql = self.enterContext(patch("jobs.infra_ops._database", return_value=(100, "migrations")))

    def test_absent_standby_foreign_request_and_scope_block_before_dispatch(self):
        self.live.return_value = dict(topology("primary"), ha=False)
        with self.assertRaisesRegex(ValueError, "NO_STANDBY"):
            ops.preview(self.req, self.client)
        for bad in (dict(component="valkey"), dict(environment="dev"), dict(release_id="foreign"),
                    dict(options={"force": True})):
            with self.assertRaises(ValueError):
                ops.preview(dict(self.req, **bad), self.client)
        self.api.assert_not_called()
        self.sql.assert_not_called()

    def test_poll_after_failover_never_reposts_and_demands_old_primary_fenced(self):
        self.live.return_value = topology("primary")
        facts = ops.preview(self.req, self.client)
        self.api.side_effect = [dict(name=OP), operation(DB, False), operation(DB), operation(DB),
                                operation(DB), operation(DB)]
        self.assertEqual(ops.execute(self.req, self.client, facts)["status"], "ACCEPTED")
        self.assertEqual(ops.reconcile(self.req, self.client, facts)["status"], "UNKNOWN")
        self.live.return_value = dict(topology("secondary"), standby=[])
        self.assertEqual(ops.reconcile(self.req, self.client, facts)["status"], "UNKNOWN")
        self.live.return_value = topology("secondary")
        self.sql.return_value = (99, "migrations")
        self.assertEqual(ops.reconcile(self.req, self.client, facts)["status"], "UNKNOWN")
        self.sql.return_value = (125, "migrations")
        result = ops.reconcile(self.req, self.client, facts)
        self.assertEqual(result["status"], "VERIFIED")
        self.assertEqual(result["wal_advanced_bytes"], 25)
        self.assertEqual(sum(c.kwargs.get("method") == "POST" for c in self.api.call_args_list), 1)
        self.assertEqual(self.api.call_args_list[0].kwargs["body"], {"requestId": self.req["request_id"]})

    def test_full_view_without_ids_requires_both_zones_to_switch(self):
        before = dict(topology(None), writer_zone="us-east5-a", standby=[], hot_standby_zone="us-east5-c")
        self.live.return_value = before
        facts = ops.preview(self.req, self.client)
        self.api.side_effect = [dict(name=OP), operation(DB, False)] + [operation(DB)] * 3
        self.assertEqual(ops.execute(self.req, self.client, facts)["status"], "ACCEPTED")
        for standby in ("us-east5-c", "us-east5-b", "us-east5-a"):
            self.live.return_value = dict(before, writer_zone="us-east5-c", hot_standby_zone=standby)
            expected = "VERIFIED" if standby == before["writer_zone"] else "UNKNOWN"
            self.assertEqual(ops.reconcile(self.req, self.client, facts)["status"], expected)

    def test_lost_reply_and_unrelated_operation_remain_unknown(self):
        self.live.return_value = topology("primary")
        facts = ops.preview(self.req, self.client)
        self.api.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            ops.execute(self.req, self.client, facts)
        self.live.return_value = topology("secondary")
        self.assertEqual(ops.reconcile(self.req, self.client, facts)["status"], "UNKNOWN")
        self.api.assert_called_once()

    @patch("infra.inspection.cluster")
    @patch("infra.inspection.slots", return_value=[[0, 16383, "node-a"]])
    def test_maintenance_does_not_claim_failover(self, slots, cluster):
        cache = dict(self.req, component="valkey", action="simulate-maintenance")
        self.live.return_value = dict(resource=CACHE, uid="cache", healthy=True,
                                      shards=1, replicas=1, version="VALKEY_7_2")
        self.api.side_effect = [dict(name=OP), operation(CACHE), operation(CACHE)]
        with patch("jobs.infra_ops.secrets.token_hex", return_value="diagnostic"):
            cluster.return_value.redis.side_effect = ["OK", "diagnostic", 7200, "diagnostic", -1]
            facts = ops.preview(cache, self.client)
            result = ops.execute(cache, self.client, facts)
            self.assertEqual(result["status"], "VERIFIED")
            self.assertTrue(result["maintenance"])
            self.assertFalse(result["primary_mapping_changed"])
            self.assertEqual(ops.reconcile(cache, self.client, facts)["status"], "UNKNOWN")
        self.assertEqual(sum(c.kwargs.get("method") == "PATCH" for c in self.api.call_args_list), 1)

    @patch("infra.inspection.cluster")
    @patch("jobs.infra_ops._history", return_value="schema")
    def test_clickhouse_eviction_requires_uid_and_same_volume(self, history, cluster):
        req = dict(self.req, component="clickhouse", action="recover")
        before = dict(resource="controller", uid="claim", generation=1, pod="old",
                      healthy=True, image="pinned")
        self.live.return_value = before
        cluster.return_value.ns = "ultra"
        facts = ops.preview(req, self.client)
        self.assertEqual(ops.execute(req, self.client, facts)["status"], "ACCEPTED")
        body = json.loads(cluster.return_value.kube.call_args.kwargs["data"])
        self.assertEqual(body["deleteOptions"], {"preconditions": {"uid": "old"}})
        self.live.return_value = dict(before, uid="wrong", pod="new")
        self.assertEqual(ops.reconcile(req, self.client, facts)["status"], "UNKNOWN")
        self.live.return_value = dict(before, pod="new")
        self.assertEqual(ops.reconcile(req, self.client, facts)["status"], "VERIFIED")
        cluster.return_value.kube.assert_called_once()

    @patch("infra.capacity.plan")
    @patch("infra.run.confirm", return_value={"resource": "pool"})
    def test_drift_blocks_node_resize_and_final_status_checks_live_shape(self, pulumi, plan):
        req = dict(self.req, component="gke", action="resize", options={"node_limit": 3})
        self.live.return_value = dict(resource="pool", healthy=True, node_limit=2, etag="1")
        plan.return_value = {"change_digest": "bound"}
        facts = ops.preview(req, self.client)
        self.live.return_value = dict(facts["before"], etag="drift")
        with self.assertRaisesRegex(ValueError, "changed"):
            ops.execute(req, self.client, facts)
        self.live.side_effect = [facts["before"], dict(facts["before"], node_limit=3)]
        self.assertEqual(ops.execute(req, self.client, facts)["status"], "VERIFIED")
        self.assertEqual(plan.call_args.kwargs["approved"], facts["pulumi"])
        pulumi.assert_called_once_with("ultra", "gke", req["request_id"])


class Probes(TestCase):
    @patch("infra.inspection.command")
    def test_missing_slots_or_replicas_are_not_healthy(self, command):
        data = dict(valkey_host="10.0.1.2", valkey_port=6379)
        p, r = ["10.1.0.1", 6379, "primary"], ["10.1.0.2", 6379, "replica"]
        for bad in ([], [[0, 16383, p]], [[0, 1000, p, r]], [[1, 16383, p, r]]):
            command.return_value = json.dumps(bad)
            with self.assertRaises(ValueError):
                inspection.slots(data)
        command.return_value = json.dumps([[0, 16383, p, r]])
        self.assertEqual(inspection.slots(data), [[0, 16383, "primary"]])

    @patch("release.runner_clients.request")
    def test_zonal_writer_without_id_is_not_a_failover_target(self, api):
        client = Mock(env="ultra", project=isolation.PROJECT, region="us-east5")
        data = dict(cluster=DB.split("/instances/")[0], database_ip="10.0.0.1")
        primary = dict(name=DB, uid="identity", state="READY", instanceType="PRIMARY",
                       availabilityType="ZONAL", ipAddress=data["database_ip"], machineConfig=dict(cpuCount=2),
                       writableNode={"zoneId": "us-east5-a"},
                       nodes=[dict(id="other", zoneId="us-east5-b", state="HEALTHY")])
        api.return_value = primary
        info = inspection.alloydb(client, data)
        self.assertEqual(api.call_args.kwargs["view"], "INSTANCE_VIEW_FULL")
        self.assertTrue(info["healthy"])
        self.assertIsNone(info["writer"])
        self.assertFalse(info["ha"])
        self.assertEqual(info["standby"], [])
        for change in (dict(availabilityType="REGIONAL"), dict(reconciling=True), dict(state="CREATING"),
                       dict(writableNode={}), dict(writableNode={"zoneId": "other-a"}),
                       dict(writableNode={"zoneId": "us-east5-a", "state": "UNHEALTHY"})):
            api.return_value = dict(primary, **change)
            self.assertFalse(inspection.alloydb(client, data)["healthy"], change)
        api.return_value = dict(primary, ipAddress="10.0.0.2")
        with self.assertRaises(ValueError):
            inspection.alloydb(client, data)

    @patch("release.runner_clients.request")
    def test_only_explicit_regional_hot_standby_can_replace_missing_node_ids(self, api):
        client = Mock(env="ultra", project=isolation.PROJECT, region="us-east5")
        data = dict(cluster=DB.split("/instances/")[0], database_ip="192.0.2.10")
        peer = dict(zoneId="us-east5-c", isHotStandby=True)
        api.return_value = dict(name=DB, uid="identity", state="READY", instanceType="PRIMARY",
                                availabilityType="REGIONAL", ipAddress=data["database_ip"],
                                machineConfig=dict(cpuCount=2), writableNode={"zoneId": "us-east5-a"}, nodes=[peer])
        result = inspection.alloydb(client, data)
        self.assertTrue(result["healthy"])
        self.assertEqual(result["hot_standby_zone"], peer["zoneId"])
        for nodes in ([], [peer, peer], [dict(peer, isHotStandby=False)], [dict(peer, zoneId="us-east5-a")],
                      [dict(peer, state="UNHEALTHY")], [dict(peer, zoneId="elsewhere-b")]):
            api.return_value["nodes"] = nodes
            self.assertFalse(inspection.alloydb(client, data)["healthy"])

    @patch("release.runner_clients.request")
    def test_standby_must_be_healthy_and_cross_zone(self, api):
        client = Mock(env="ultra", project=isolation.PROJECT, region="us-east5")
        data = dict(cluster=DB.split("/instances/")[0], database_ip="10.0.0.1")
        node = dict(state="HEALTHY", zoneId="us-east5-a", id="primary")
        api.return_value = dict(name=DB, uid="identity", state="READY", instanceType="PRIMARY",
                                availabilityType="REGIONAL", ipAddress=data["database_ip"],
                                machineConfig=dict(cpuCount=2), writableNode=node)
        for zone, state, expected in (("a", "HEALTHY", []), ("b", "UNHEALTHY", []),
                                      ("b", "HEALTHY", ["secondary"])):
            api.return_value["nodes"] = [dict(node, zoneId="us-east5-" + zone, id="secondary", state=state)]
            self.assertEqual(inspection.alloydb(client, data)["standby"], expected)
        api.return_value["name"] = "foreign"
        with self.assertRaises(ValueError):
            inspection.alloydb(client, data)

    @patch("infra.inspection.stack")
    def test_cloud_paths_are_scoped(self, stack):
        client = Mock(project=isolation.PROJECT, env="ultra", region="us-east5")
        stack.return_value = {"template_version": "v8"}
        client.gce.return_value = {"name": "ultra-runner-v8", "id": "41"}
        inspection.health("runner-infra", client)
        client.gce.assert_called_once_with(
            "compute/v1/projects/example-ultra/global/instanceTemplates/ultra-runner-v8")
        client.gce.return_value = {"name": "other-runner-v8", "id": "41"}
        with self.assertRaises(ValueError):
            inspection.health("runner-infra", client)
        client.gce.return_value = {"name": "ultra", "id": "42"}
        inspection.health("network", client)
        client.gce.assert_called_with("compute/v1/projects/example-ultra/global/networks/ultra")

    @patch("release.runner_clients.request")
    def test_live_cluster_and_cache_endpoints(self, api):
        client = Mock(project=isolation.PROJECT, env="ultra", region="us-east5")
        url = f"https://container.googleapis.com/v1/{PREFIX}/clusters/ultra/nodePools/ultra"
        api.return_value = dict(name="ultra", etag="generation", selfLink=url, status="RUNNING",
                                config=dict(machineType="e2-standard-4"), locations=["us-east5-b"],
                                autoscaling=dict(totalMaxNodeCount=3))
        result = inspection.gke(client, dict(cluster="ultra", namespace="ultra"))
        self.assertEqual(result["node_limit"], 3)
        self.assertEqual(api.call_args.args[0], url)
        api.return_value["selfLink"] = url.replace("ultra", "cp-stage")
        with self.assertRaises(ValueError):
            inspection.gke(client, dict(cluster="ultra", namespace="ultra"))
        endpoint = dict(ipAddress="10.1.2.3", port=6379, connectionType="CONNECTION_TYPE_DISCOVERY")
        api.return_value = dict(name=CACHE, state="ACTIVE", uid="u", shardCount=1, engineVersion="VALKEY_7_2",
                                endpoints=[dict(connections=[dict(pscAutoConnection=endpoint)])])
        result = inspection.valkey(client, dict(valkey_host="10.1.2.3", valkey_port=6379))
        self.assertEqual(result["replicas"], 0)
        self.assertEqual(api.call_args.args[0], f"https://memorystore.googleapis.com/v1/{CACHE}")
        with self.assertRaises(ValueError):
            inspection.valkey(client, dict(valkey_host="10.1.2.4", valkey_port=6379))

    @patch("jobs.infra_ops.subprocess.run")
    @patch.dict(os.environ, {"CP_DATABASE_URL": "postgresql://reader:pass@10.2.1.1/db"})
    def test_database_probe_requires_matching_endpoint_and_write_role(self, invoke):
        data = dict(database_ip="10.2.1.1", database_port=5432)
        with self.assertRaises(ValueError):
            ops._database(dict(data, database_ip="10.2.1.2"))
        invoke.assert_not_called()
        invoke.return_value.stdout = "f|123|migrations"
        with self.assertRaises(ValueError):
            ops._database(data)
        invoke.return_value.stdout = "t|123|migrations"
        self.assertEqual(ops._database(data)[0], 123)
        self.assertNotIn("pass", str(invoke.call_args.args))
        self.assertEqual(invoke.call_args.kwargs["env"]["PGSSLMODE"], "require")

    @patch("infra.inspection.cluster")
    def test_exclusive_telemetry_writer_and_bound_claim(self, cluster):
        k = cluster.return_value
        k.ns = "ultra"
        pod = dict(metadata=dict(namespace=k.ns, name="clickhouse-0", uid="pod",
                                 ownerReferences=[dict(controller=True, uid="db")]),
                   spec=dict(volumes=[dict(persistentVolumeClaim={"claimName": "telemetry"})],
                             containers=[dict(name="clickhouse", image="pinned",
                                              resources=dict(requests=dict(cpu="1", memory="2Gi")))]),
                   status={"conditions": [dict(type="Ready", status="True")]})
        workload = dict(metadata=dict(namespace=k.ns, uid="db", generation=1), spec=dict(replicas=1),
                        status=dict(observedGeneration=1, currentRevision="v1", updateRevision="v1"))
        claim = dict(metadata=dict(namespace=k.ns, uid="pvc"),
                     spec=dict(volumeName="ultra-telemetry", accessModes=["ReadWriteOnce"]),
                     status=dict(phase="Bound", capacity=dict(storage="100Gi")))
        k.kube.side_effect = [json.dumps(obj) for obj in
                              [workload, claim, dict(items=[pod]), workload, claim, dict(items=[pod, pod])]]
        live = inspection.clickhouse(Mock())
        self.assertTrue(live["healthy"])
        self.assertFalse(live["expandable"])
        with self.assertRaisesRegex(ValueError, "exclusive"):
            inspection.clickhouse(Mock())
