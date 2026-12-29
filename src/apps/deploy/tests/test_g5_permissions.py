"""The management host diagnoses a live service account without VM mutations."""
from copy import deepcopy
import json
import uuid
from unittest import TestCase
from unittest.mock import MagicMock, patch

from infra import isolation
from release import iam_probe, scaler_iam as iam


class WorkloadProbe(TestCase):
    def setUp(self):
        project = isolation.PROJECT
        self.cloud = dict(environment="ultra", project=project, region="us-east5", subnet="ultra",
                          template="ultra-runner-v1", bucket="ultra-releases")
        self.runner = dict(template_version="v1")
        for key in ("system", "data"):
            self.runner[key + "_image"] = dict(path=f"projects/{project}/global/images/ultra-{key}")
        self.disk_root = f"https://www.googleapis.com/compute/v1/projects/{project}/zones/us-east5-a/disks/"
        self.vm = dict(project=project, channel="release", zone="us-east5-a", name="ultra-next-test-0001",
                       disks=[self.disk_root + "boot", self.disk_root + "data"])
        self.checks = iam.requirements(self.cloud, self.runner, self.vm)
        self.grants = {key: list(permissions) for key, (_, permissions) in self.checks.items()}
        self.grants["project"] = iam.READ + iam.CREATE

    def test_permission_losses_and_project_wide_deletion_block(self):
        self.assertEqual(iam.assess(self.checks, self.grants)["status"], "VERIFIED")
        for group, permissions in self.grants.items():
            for missing in permissions:
                with self.subTest(group=group, missing=missing):
                    partial = dict(self.grants, **{group: [v for v in permissions if v != missing]})
                    result = iam.assess(self.checks, partial)
                    self.assertEqual(result["status"], "BLOCKED")
                    self.assertEqual(result["missing"], {group: [missing]})
        for unsafe in iam.BROAD:
            grants = dict(self.grants, project=self.grants["project"] + [unsafe])
            self.assertEqual(iam.assess(self.checks, grants)["unsafe_project_grants"], [unsafe])

    def test_zero_hosts_never_proves_deletion(self):
        del self.grants["instance"]
        with self.assertRaises(ValueError):
            iam.assess(self.checks, self.grants)
        del self.grants["data_disk"]
        checks = iam.requirements(self.cloud, self.runner)
        result = iam.assess(checks, self.grants)
        self.assertFalse(result["live_instance_checked"])
        self.assertEqual(result["status"], "BLOCKED")

    def test_scoped_resources_only(self):
        for wrong in (dict(name="other-0001"), dict(zone="us-west1-a"), dict(channel="mock"),
                      dict(disks=["boot", self.disk_root.replace("us-east5-a", "us-west1-a") + "data"])):
            with self.assertRaises(ValueError):
                iam.requirements(self.cloud, self.runner, dict(self.vm, **wrong))
        for wrong in (dict(template="ultra-runner-v2"), dict(bucket="ultra-mock-x"), dict(subnet="other")):
            with self.assertRaises(ValueError):
                iam.requirements(dict(self.cloud, **wrong), self.runner)

    def test_only_diagnostic_requests_and_no_bearer_in_report(self):
        def open_request(request, timeout):
            response = MagicMock()
            stream = response.__enter__.return_value
            if request.full_url.startswith("http://metadata.google.internal/"):
                stream.headers = {"Metadata-Flavor": "Google"}
                stream.read.return_value = b'{"access_token":"fixture"}'
            else:
                self.assertEqual(request.headers["Authorization"], "Bearer fixture")
                if request.get_method() == "GET":
                    self.assertTrue(request.full_url.endswith("/iam/testPermissions?permissions=storage.objects.get"))
                    permissions = ["storage.objects.get"]
                else:
                    self.assertTrue(request.full_url.endswith("testIamPermissions"))
                    permissions = json.loads(request.data)["permissions"]
                stream.read.return_value = json.dumps({"permissions": permissions})
            return response

        with patch.object(iam_probe, "build_opener") as opener:
            opener.return_value.open.side_effect = open_request
            result = iam_probe.probe(self.checks)
            self.assertEqual(result.keys(), self.grants.keys())
            self.assertNotIn("fixture", json.dumps(result))
            with self.assertRaises(ValueError):
                iam_probe.probe({"bad": ("https://example.org/testIamPermissions", [])})

    def fixture(self, count=1):
        cluster, client = MagicMock(), MagicMock(env="ultra")
        client.discover.return_value = {
            str(i): dict(self.vm, name=f"ultra-next-test-{i:04d}",
                         disks=[self.disk_root + kind + str(i) for kind in ("boot", "data")])
            for i in range(1, count + 1)}
        pool = dict(verified=True, unresolved=False, inflight=0, instances=count,
                    stable_candidate_tag="r2", stable_manifest_sha256="f"*64)
        self.account = dict(metadata=dict(name="autoscaler-next", namespace="ultra", uid=str(uuid.uuid4())))
        image = f"us-east5-docker.pkg.dev/{isolation.PROJECT}/ultra-images/autoscaler@sha256:" + "b"*64
        spec = dict(serviceAccountName="autoscaler-next", containers=[dict(name="autoscaler", image=image)])
        cluster.get.return_value = dict(metadata=dict(uid=str(uuid.uuid4()), generation=1),
                                        spec=dict(template=dict(spec=spec)))
        self.pods = [dict(metadata=dict(uid=str(uuid.uuid4()), namespace="ultra", name=f"autoscaler-next-{i}"),
                          spec=deepcopy(spec), status=dict(phase="Running",
                          conditions=[dict(type="Ready", status="True")])) for i in range(2)]
        self.enterContext(patch.object(isolation, "managed", return_value=True))
        self.enterContext(patch.object(iam.inspection, "cluster", return_value=cluster))
        self.enterContext(patch.object(iam.inspection, "stack", return_value=self.cloud))
        self.enterContext(patch.object(iam, "state_config", return_value=dict(gcp=self.cloud)))
        self.enterContext(patch.object(iam.runner_ops, "pool", return_value=pool))
        self.enterContext(patch.object(iam.candidate, "download", return_value=(None, dict(runner_next=self.runner))))
        return cluster, client

    def replies(self, cluster, first, second, account=None, pods=None):
        cluster.kube.side_effect = map(json.dumps, [
            self.account, dict(items=self.pods), first, second, account or self.account,
            dict(items=list(reversed(self.pods if pods is None else pods)))])

    def test_probe_bound_to_ksa_and_live_pod(self):
        cluster, client = self.fixture()
        for changed in (False, True):
            with self.subTest(changed=changed):
                after = deepcopy(self.account)
                if changed:
                    after["metadata"]["uid"] = str(uuid.uuid4())
                self.replies(cluster, self.grants, self.grants, account=after)
                if changed:
                    with self.assertRaisesRegex(ValueError, "changed"):
                        iam.inspect(client)
                else:
                    self.assertEqual(iam.inspect(client)["status"], "VERIFIED")

    def test_both_replicas_check_every_host_and_disk(self):
        cluster, client = self.fixture(4)
        for i in range(2, 5):
            self.grants[f"instance_{i}"] = iam.INSTANCE
            self.grants[f"data_disk_{i}"] = ["compute.disks.resize"]
        self.replies(cluster, self.grants, self.grants)
        result = iam.inspect(client)
        self.assertEqual((result["status"], result["replicas_checked"], result["instances_checked"]),
                         ("VERIFIED", 2, 4))
        commands = [call.args for call in cluster.kube.call_args_list if call.args[0] == "exec"]
        self.assertEqual([args[2] for args in commands], ["autoscaler-next-0", "autoscaler-next-1"])
        for args in commands:
            checks = json.loads(args[-1])
            self.assertIn("compute.globalOperations.list", checks["project"][1])
            self.assertIn("compute.instances.setMetadata", checks["project"][1])
            self.assertIn("compute.networks.get", checks["project"][1])
            self.assertIn("resourcemanager.projects.get", checks["project"][1])
            self.assertIn("servicenetworking.services.get", checks["project"][1])
            self.assertNotIn("compute.globalAddresses.get", checks["project"][1])
            self.assertTrue(checks["peering_range"][0].endswith("/global/addresses/ultra-services/testIamPermissions"))
            self.assertEqual(checks["peering_range"][1], ["compute.globalAddresses.get"])
            self.assertIn("compute.subnetworks.get", checks["subnet"][1])
            self.assertTrue(checks["instance_4"][0].endswith("/instances/ultra-next-test-0004/testIamPermissions"))
            self.assertTrue(checks["data_disk_4"][0].endswith("/disks/data4/testIamPermissions"))
        for kind in ("instance_4", "data_disk_4"):
            denied = {**self.grants, kind: []}
            self.replies(cluster, denied, denied)
            self.assertEqual(iam.inspect(client)["missing"][kind], sorted(self.grants[kind]))
            for first, second in ((self.grants, denied), (denied, self.grants)):
                self.replies(cluster, first, second)
                result = iam.inspect(client)
                self.assertEqual(result["status"], "BLOCKED")
                self.assertEqual(result["reason"], "REPLICA_PERMISSION_MISMATCH")

    def test_oversized_pool_never_uses_a_sample(self):
        cluster, client = self.fixture(5)
        with self.assertRaises(ValueError):
            iam.inspect(client)
        cluster.kube.assert_not_called()

    def test_rollout_or_inventory_change_invalidates_probe(self):
        cluster, client = self.fixture()
        for i in range(2):
            after = deepcopy(self.pods)
            after[i]["metadata"]["uid"] = str(uuid.uuid4())
            self.replies(cluster, self.grants, self.grants, pods=after)
            with self.assertRaisesRegex(ValueError, "changed"):
                iam.inspect(client)
        self.replies(cluster, self.grants, self.grants)
        client.discover.side_effect = [client.discover.return_value, {"2": self.vm}]
        with self.assertRaisesRegex(ValueError, "changed"):
            iam.inspect(client)

    def test_replica_readiness_identity_and_ambiguity(self):
        cluster, client = self.fixture()
        for after in (dict(status=dict(phase="Pending")), dict(spec=dict(serviceAccountName="other")),
                      dict(metadata=self.pods[0]["metadata"])):
            changed = [self.pods[0], dict(self.pods[1], **after)]
            self.replies(cluster, self.grants, self.grants, pods=changed)
            with self.assertRaises(ValueError):
                iam.inspect(client)
        self.replies(cluster, self.grants, self.grants, pods=self.pods + [self.pods[0]])
        with self.assertRaises(ValueError):
            iam.inspect(client)
