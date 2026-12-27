"""The management host diagnoses a live service account without VM mutations."""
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
        self.vm = dict(project=project, channel="release", zone="us-east5-a", name="ultra-next-test-0001")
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
        checks = iam.requirements(self.cloud, self.runner)
        result = iam.assess(checks, self.grants)
        self.assertFalse(result["live_instance_checked"])
        self.assertEqual(result["status"], "BLOCKED")

    def test_scoped_resources_only(self):
        for wrong in (dict(name="other-0001"), dict(zone="us-west1-a"), dict(channel="mock")):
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

    def test_probe_bound_to_ksa_and_live_pod(self):
        cluster, client = MagicMock(), MagicMock(env="ultra")
        client.discover.return_value = {"one": self.vm}
        pool = dict(verified=True, unresolved=False, inflight=0, instances=1,
                    stable_candidate_tag="r2", stable_manifest_sha256="f"*64)
        account = dict(metadata=dict(name="autoscaler-next", namespace="ultra", uid=str(uuid.uuid4())))
        image = f"us-east5-docker.pkg.dev/{isolation.PROJECT}/ultra-images/autoscaler@sha256:" + "b"*64
        spec = dict(serviceAccountName="autoscaler-next", containers=[dict(name="autoscaler", image=image)])
        cluster.get.return_value = dict(spec=dict(template=dict(spec=spec)))
        pods = [dict(metadata=dict(uid=str(uuid.uuid4()), name=f"autoscaler-next-{i}"), spec=spec,
                     status=dict(phase="Running", conditions=[dict(type="Ready", status="True")])) for i in range(2)]
        with (patch.object(isolation, "managed", return_value=True),
              patch.object(iam.inspection, "cluster", return_value=cluster),
              patch.object(iam.inspection, "stack", return_value=self.cloud),
              patch.object(iam, "state_config", return_value=dict(gcp=self.cloud)),
              patch.object(iam.runner_ops, "pool", return_value=pool),
              patch.object(iam.candidate, "download", return_value=(None, dict(runner_next=self.runner)))):
            for changed in (False, True):
                after = json.loads(json.dumps(account))
                if changed:
                    after["metadata"]["uid"] = str(uuid.uuid4())
                cluster.kube.side_effect = map(json.dumps, [account, dict(items=pods), self.grants, pods[0], after])
                if changed:
                    with self.assertRaisesRegex(ValueError, "changed"):
                        iam.inspect(client)
                else:
                    self.assertEqual(iam.inspect(client)["status"], "VERIFIED")
