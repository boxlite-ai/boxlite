"""Exercise resource-level access failures and service rollback after a Runner change."""
from copy import deepcopy
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
from uuid import uuid4

from release import release_permissions as access, service_versions as versions, state


class Access(TestCase):
    def test_preflight_before_first_generation_needs_no_service_history(self):
        from release import engine
        ctx = SimpleNamespace(region="us-east5", audit=lambda: {"entry": "managed-iam"})
        with patch.dict(os.environ, CP_LOCAL_RUN=""), patch.object(engine.isolation, "managed", return_value=True), \
                patch.object(engine, "Clients", return_value=SimpleNamespace()):
            client = engine.new_client(ctx, str(uuid4()))
            self.assertFalse(hasattr(client, "release_scope"))
            access.lifecycle.current.assert_not_called()

    def setUp(self):
        self.ctx = SimpleNamespace(region="us-east5")
        self.enterContext(patch.object(access.lifecycle, "current"))
        self.enterContext(patch.object(access.lifecycle, "token", return_value="not-for-output"))
        self.connect = self.enterContext(patch.object(access.lifecycle, "connect"))
        self.request = self.enterContext(patch.object(access.runner_clients, "request"))
        self.kube = self.enterContext(patch.object(access.k8s_ops, "_cluster")).return_value

    def test_multiple_project_denials_and_network_timeout(self):
        self.request.return_value = {"permissions": ["container.clusters.get"]}
        self.connect.side_effect = TimeoutError("sensitive-response")
        got = access.inspect(self.ctx, "api")
        self.assertEqual(got["container.deployments.update"], "DENIED")
        self.assertEqual(got["compute.networks.get"], "UNCONFIRMED")
        self.assertEqual(got["resources"], "UNREACHABLE")
        self.assertEqual(got["rbac"], "NOT_CHECKED")
        self.kube.kube.assert_not_called()
        self.assertNotIn("sensitive-response", str(got))

    def test_personal_iam_denials_include_exact_resource_kinds_without_account_or_token(self):
        from release import candidate, candidate_delivery
        self.request.side_effect = lambda url, token, **kw: {"permissions": []}
        checks = {"identity": ("identity-url", ["iam.serviceAccounts.actAs"]),
                  "instance": ("instance-url", ["compute.instances.delete"])}
        with patch.object(candidate_delivery, "_Mac"), patch.object(access, "personal_checks", return_value=checks), \
                patch.object(candidate, "download", return_value=(None, {})):
            failures = access.personal("operator", dict(tag="r1", sha256="b"*64), "bucket")
        self.assertEqual(failures, {"personal.identity.iam.serviceAccounts.actAs": "DENIED",
                                    "personal.instance.compute.instances.delete": "DENIED"})

    def test_bound_network_and_component_specific_rbac(self):
        self.request.side_effect = [{"permissions": list(access.PROJECT)}, dict(name="ultra", location="us-east5")]
        def review(*args, data, timeout):
            attrs = json.loads(data)["spec"]["resourceAttributes"]
            self.assertEqual(attrs["namespace"], "ultra")
            if attrs["resource"] == "leases":
                raise TimeoutError("not-for-output")
            return json.dumps(dict(status=dict(allowed=attrs.get("subresource") != "proxy")))
        self.kube.kube.side_effect = review
        self.assertEqual(access.inspect(self.ctx, "autoscaler"),
                         {"rbac.get.leases/autoscaler-next": "UNREACHABLE", "rbac.get.pods/proxy": "DENIED"})


class IndependentRollback(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        gen = str(uuid4())
        self.ctx = SimpleNamespace(directory=root, scope=lambda req: dict(generation=gen))
        self.client = SimpleNamespace(release_scope=(root, gen), project="example", region="us-east5")
        self.status = dict(verified=True, unresolved=False, inflight=0, stable_candidate_tag="r2",
                           stable_manifest_sha256="a"*64)
        cfg = dict(api="d"*64, autoscaler="c"*64)
        sql = {"0001_base.sql": "b"*64}
        self.old = dict(configs=cfg, runner_next=dict(binary_digest="old", native_sha256="host"),
                        runner=dict(version=2), migrations=sql, compatibility=dict(minimum=1),
                        dependencies=dict(runtime="v1"), evidence={})
        self.new = deepcopy(self.old)
        self.new["runner_next"]["binary_digest"] = "new"
        self.enterContext(patch.object(versions.isolation, "managed", return_value=True))
        self.enterContext(patch.object(versions.candidate, "download", return_value=(None, self.new)))
        self.enterContext(patch.object(versions.candidate, "validate"))
        self.enterContext(patch.object(versions.candidate, "snapshots", return_value=(cfg, sql)))
        self.enterContext(patch.object(versions.infra, "outputs"))
        self.enterContext(patch.object(versions.components, "scope", return_value=dict(project="example", region="us-east5")))
        self.database = self.enterContext(patch.object(versions.service_recovery, "_migrations",
                                                       return_value=dict(status="VERIFIED", migrations=sql)))

    def pin(self, component):
        req = dict(component=component, tag="manual-v1.0.1", sha256="f"*64, action="deploy",
                   request_id=str(uuid4()), release_id=str(uuid4()))
        result = dict(req, manifest_sha256=req["sha256"], digest="1"*64, status="VERIFIED")
        state.write_record(self.ctx.directory / req["release_id"] / (req["request_id"]+".json"), result)
        versions.record(self.ctx, req, result)
        return dict(req, action="rollback")

    def test_stable_runner_advanced_verified_api_and_scaler_only(self):
        for name in ("api", "autoscaler"):
            req = self.pin(name)
            for action in ("preview", "rollback"):
                versions.require_compatible(dict(req, action=action, rollback_preview=True),
                                            self.old, self.client, self.status, self.ctx.directory)
            with self.assertRaises(ValueError):
                versions.require_compatible(dict(req, action="deploy"), self.old, self.client, self.status,
                                            self.ctx.directory)
        self.assertEqual(self.database.call_count, 4)

    def test_reject_changed_protocol_configuration_host_or_missing_schema(self):
        req = self.pin("api")
        for field in ("runner", "compatibility", "dependencies", "runner_next", "configs"):
            with self.subTest(field=field), self.assertRaises((ValueError, KeyError)):
                versions.require_compatible(
                    req, dict(self.old, **{field: {}}), self.client, self.status, self.ctx.directory)
        self.database.return_value = dict(status="UNKNOWN")
        with self.assertRaises(ValueError):
            versions.require_compatible(req, self.old, self.client, self.status, self.ctx.directory)
