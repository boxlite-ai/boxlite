"""No providers, credentials or network required. Exercise the actual six programs."""
import json
import os
import runpy
import subprocess
import sys
from unittest import TestCase
from unittest.mock import MagicMock, patch

from infra import isolation, run

ENV = {"CP_ENVIRONMENT": "dev", "CP_REGION": "us-east5", "CP_GCP_PROJECT": "example-next", "CP_PULUMI_ORG": "test",
       "CP_RELEASE_BUCKET": "test-next", "CP_BILLING_ACCOUNT": "limited",
       "CP_SYSTEM_IMAGE": "projects/test-images/global/images/system",
       "CP_DATA_IMAGE": "projects/test-images/global/images/ext4",
       "CP_CLICKHOUSE_IMAGE": "test/image@sha256:" + "a"*64}


def environment(env):
    settings = dict(ENV, CP_ENVIRONMENT=env)
    if env == "ultra":
        settings.update(CP_GCP_PROJECT="example-ultra", CP_RELEASE_BUCKET="ultra-mock-artifacts",
                        CP_SYSTEM_IMAGE="projects/example-ultra/global/images/ultra-mock-system",
                        CP_DATA_IMAGE="projects/example-ultra/global/images/ultra-mock-data",
                        CP_INFRA_IDENTITY="ultra-infra@example-ultra.iam.gserviceaccount.com")
    return settings


def ultra_outputs(module):
    root = "projects/example-ultra"
    subnet = f"{root}/regions/us-east5/subnetworks/ultra"
    by_module = {
        "network": dict(network="ultra", network_id=root+"/global/networks/ultra",
                        subnet="ultra", subnet_id=subnet, psc_subnet_id=subnet+"-psc",
                        cidr="10.110.0.0/16", pod_cidr="10.111.0.0/16", private_dns="ultra"),
        "gke": dict(namespace="ultra", cluster="ultra", endpoint="10.0.0.5", certificate="Y2E=",
                    api="https://api.ultra.internal:8443", envoy="redis://envoy.ultra.internal:6379"),
        "runner-infra": dict(bucket="ultra-mock-artifacts", template="ultra-runner-v1", template_version="v1"),
    }
    return dict(outputs(module), environment="ultra", project="example-ultra", **by_module.get(module, {}))


def outputs(module):
    return dict(module=module, environment="dev", project="example-next", region="us-east5")


def request(module="all", **options):
    return dict(component=module, environment="dev", request_id="r", action="apply",
                options=options, sha256="b"*64)


@patch.dict(os.environ, ENV)
class Infra(TestCase):
    def test_private_control_plane_only_accepts_management_host(self):
        with patch.dict(os.environ, CP_ULTRA_MANAGEMENT_IP="10.110.0.5"):
            config = isolation.authorized_networks("10.110.0.0/16", "generation")
            self.assertFalse(config["gcp_public_cidrs_access_enabled"])
            self.assertTrue(config["private_endpoint_enforcement_enabled"])
            self.assertEqual(config["cidr_blocks"][0]["cidr_block"], "10.110.0.5/32")
            with self.assertRaises(ValueError):
                isolation.authorized_networks("10.111.0.0/16", "generation")

    def test_declared_stacks_have_scoped_resources(self):
        for env, module in run.discover():
            with self.subTest(env=env, module=module), patch.dict(os.environ, environment(env)):
                self.check_stack(env, module)

    def test_native_dispatch_uses_only_the_existing_private_api(self):
        with patch.dict(os.environ, environment("ultra")):
            self.check_stack("ultra", "gke", dispatch=50052)
            for port in (0, 8443, 8080, 65536, True):
                with self.subTest(port=port), self.assertRaisesRegex(ValueError, "dispatch listener"):
                    self.check_stack("ultra", "gke", dispatch=port)

    def test_native_hyperdx_has_persistent_private_mongo(self):
        with patch.dict(os.environ, dict(environment("ultra"), CP_RELEASE_BUCKET="ultra-artifacts")):
            self.check_stack("ultra", "observability")
        with patch.dict(os.environ, dict(environment("ultra"), CP_RELEASE_BUCKET="other-artifacts")):
            with self.assertRaisesRegex(ValueError, "ultra release bucket"):
                self.check_stack("ultra", "observability")

    def test_optional_reader_is_private_and_only_for_native_ultra(self):
        with patch.dict(os.environ, dict(environment("ultra"), CP_ULTRA_MANAGEMENT_IP="10.0.0.2")):
            with self.assertRaisesRegex(ValueError, "native ultra"):
                self.check_stack("ultra", "observability", reader=True)
            with patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-artifacts"):
                self.check_stack("ultra", "observability", reader=True)

    def test_metadata_volume_only_belongs_to_the_ultra_observability_claim(self):
        urn = "urn:pulumi:ultra::cp-observability::kubernetes:core/v1:PersistentVolume::hyperdx-mongo"

        def volume(name, namespace):
            return {"metadata": {"name": "ultra-hyperdx-mongo"},
                    "spec": {"claimRef": {"name": name, "namespace": namespace}}}

        native = volume("hyperdx-mongo", "ultra")
        isolation.check_step(dict(urn=urn, newState=dict(inputs=native)))
        for key, inputs in ((urn, volume("hyperdx-mongo", "cp-dev")),
                            (urn, volume("other", "ultra")),
                            (urn, dict(native, metadata={"name": "ultra-telemetry"})),
                            (urn.replace("cp-observability", "cp-gke"), native),
                            (urn.replace("::hyperdx-mongo", "::foreign"), native)):
            with self.subTest(urn=key, values=inputs), self.assertRaises(ValueError):
                isolation.check_step(dict(urn=key, oldState=dict(inputs=inputs)))

    def test_private_issuer_requires_native_and_never_exposes_admin(self):
        with patch.dict(os.environ, environment("ultra")):
            with self.assertRaisesRegex(ValueError, "native dispatch"):
                self.check_stack("ultra", "gke", issuer=True)
            self.check_stack("ultra", "gke", dispatch=50052, issuer=True)

    def check_stack(self, env, module, dispatch=None, issuer=False, reader=False):
        folder = run.ROOT / module
        self.assertIn(f"name: cp-{module}\n", (folder / "Pulumi.yaml").read_text())
        values = dict(line.strip()[3:].split(": ", 1)
                      for line in (folder / f"Pulumi.{env}.yaml").read_text().splitlines()[1:])
        self.assertEqual(values["environment"], env)
        if reader:
            values.update(ckReader="true", ckReaderSecret="ultra-ck-reader-" + "1"*16)
        p, gcp, k = MagicMock(), MagicMock(), MagicMock()
        p.get_stack.return_value = env
        p.get_project.return_value = "cp-" + module
        settings = p.Config.return_value
        settings.require.side_effect = values.__getitem__
        settings.get_bool.side_effect = lambda key: issuer if key == "runnerIssuer" else values.get(key) == "true"
        settings.get_int.side_effect = lambda key: dispatch if key == "nativeDispatchPort" else None
        settings.require_int.side_effect = lambda key: int(values[key])
        settings.require_bool.side_effect = lambda key: values[key] == "true"
        modules = {"pulumi": p, "pulumi_gcp": gcp, "pulumi_kubernetes": k,
                   "pulumi_random": MagicMock()}
        with patch.dict(sys.modules, modules):
            sys.modules.pop("infra.shared", None)
            runpy.run_path(str(folder / "__main__.py"))
        self.assertEqual({call.args[0] for call in p.StackReference.call_args_list},
                         {run.scope(env, m) for m in run.DEPENDENCIES[module]})
        records = {call.args[0]: call.args[1] for call in p.export.call_args_list}
        self.assertEqual(records["environment"], env)
        self.assertEqual(records["module"], module)
        gcp.compute.Instance.assert_not_called()
        prefix = "ultra" if env == "ultra" else "cp-" + env
        if module == "valkey":
            instance = gcp.memorystore.Instance.call_args.kwargs
            self.assertEqual(instance["engine_version"], "VALKEY_9_1" if env == "ultra" else "VALKEY_7_2")
            self.assertEqual(instance["shard_count"], {"ultra": 2, "dev": 3, "stage": 3, "prod": 6}[env])
            self.assertEqual(instance["replica_count"], 1)
            self.assertEqual(instance["node_type"], "STANDARD_SMALL")
        if env == "ultra":
            gcp.billing.Budget.assert_not_called()
            gcp.projects.IAMMember.assert_not_called()
            gcp.projects.IAMCustomRole.assert_not_called()
            gcp.storage.BucketIAMMember.assert_not_called()
            gcp.serviceaccount.IAMMember.assert_not_called()
            self.assertEqual(gcp.Provider.call_args.kwargs["default_labels"], {"boxlite-stage": "ultra"})
        else:
            gcp.billing.Budget.assert_called_once()
        self.assertIn(f"{prefix}-{module}@", gcp.Provider.call_args.kwargs["impersonate_service_account"])
        if module == "network":
            self.assertEqual(gcp.compute.Network.call_args.kwargs["name"], prefix)
            self.assertEqual(gcp.compute.Subnetwork.call_args_list[0].kwargs["name"], prefix)
        if module == "gke":
            pool = gcp.container.NodePool.call_args.kwargs
            self.assertEqual(pool["autoscaling"], {
                "total_min_node_count": 3 if env == "ultra" else 2,
                "total_max_node_count": {"ultra": 4, "dev": 8, "stage": 15, "prod": 40}[env],
            })
            self.assertNotIn("node_count", pool)
            services = {call.args[0]: call.kwargs for call in k.core.v1.Service.call_args_list}
            ports = [{"name": "api", "port": 8443, "targetPort": 8443}]
            if dispatch is not None:
                ports.append({"name": "dispatch", "port": dispatch, "targetPort": dispatch})
                self.assertEqual(records["native_dispatch_port"], dispatch)
                self.assertIs(records["mock_commerce"], True)
            else:
                self.assertNotIn("native_dispatch_port", records)
                self.assertNotIn("mock_commerce", records)
            self.assertEqual(services["api"]["spec"]["ports"], ports)
            self.assertEqual(services["api"]["metadata"]["annotations"]["networking.gke.io/load-balancer-type"],
                             "Internal")
            self.assertEqual(len(services["envoy"]["spec"]["ports"]), 1)
            ingress = k.networking.v1.NetworkPolicy.call_args.kwargs["spec"]["ingress"]
            if issuer:
                self.assertEqual(records["runner_issuer"], "https://autoscaler.ultra.internal:8443")
                private = services["autoscaler"]
                self.assertEqual(private["metadata"]["annotations"]["networking.gke.io/load-balancer-type"],
                                 "Internal")
                self.assertEqual(private["spec"]["ports"], [{"name": "autoscaler", "port": 8443, "targetPort": 8443}])
                self.assertEqual(private["spec"]["selector"]["boxlite-channel"], "release")
                self.assertEqual(private["spec"]["externalTrafficPolicy"], "Local")
                self.assertEqual(len(private["spec"]["loadBalancerSourceRanges"]), 1)
                self.assertEqual(ingress[2]["ports"], [{"protocol": "TCP", "port": 8443}])
                self.assertIn("ipBlock", ingress[2]["from"][0])
            else:
                self.assertNotIn("runner_issuer", records)
                self.assertNotIn("autoscaler", services)
                self.assertEqual(len(ingress), 2)
            self.assertTrue(all("podSelector" in peer for peer in ingress[1]["from"]))
            cluster = gcp.container.Cluster.call_args.kwargs
            if env == "ultra":
                self.assertIn("master_authorized_networks_config", cluster)
                authorize = cluster["master_authorized_networks_config"]
                self.assertTrue(cluster["private_cluster_config"]["enable_private_endpoint"])
                self.assertIsNotNone(authorize)
            else:
                self.assertNotIn("master_authorized_networks_config", cluster)
            lease = k.coordination.v1.Lease.call_args.kwargs
            self.assertNotIn("spec", lease)
            self.assertEqual(lease["metadata"], {"name": "autoscaler-next", "namespace": prefix})
            rules = k.rbac.v1.Role.call_args.kwargs["rules"]
            self.assertEqual(rules[0]["resourceNames"], ["autoscaler-next"])
            self.assertEqual(rules[0]["verbs"], ["get", "update"])
            self.assertEqual(records["api"], f"https://api.{env}.internal:8443")
            self.assertEqual(records["envoy"], f"redis://envoy.{env}.internal:6379")
        if module == "alloydb":
            user = gcp.alloydb.Cluster.call_args.kwargs["initial_user"]
            credential = gcp.secretmanager.SecretVersion.call_args.kwargs["secret_data"]
            self.assertIs(user["password"], credential)
            self.assertFalse({"password", "initial_user", "database_url"}.intersection(records))
            gcp.secretmanager.SecretIamMember.assert_not_called()
        if module == "runner-infra":
            template = gcp.compute.InstanceTemplate.call_args.kwargs
            if env == "ultra":
                self.assertEqual(template["name"], "ultra-runner-v1")
                self.assertEqual(template["service_account"]["email"],
                                 "ultra-runner@example-ultra.iam.gserviceaccount.com")
            self.assertEqual(len(template["disks"]), 2)
            self.assertFalse(template["disks"][1]["auto_delete"])
            self.assertFalse(any(".internal" in s for s in template["metadata"].values()))
            self.assertNotIn("access_configs", template["network_interfaces"][0])
        if module == "observability":
            self.assertEqual(records["otlp"], f"http://otel.{env}.internal:4318")
            self.assertNotIn("password", records)

            def by_name(resource):
                return {c.args[0]: c.kwargs for c in resource.call_args_list}

            rules = by_name(k.networking.v1.NetworkPolicy)
            ingress = rules["telemetry"]["spec"]["ingress"]
            if reader:
                self.assertEqual(len(ingress), 3)
                self.assertEqual(ingress[-1]["ports"], [{"protocol": "TCP", "port": 8443}])
                self.assertEqual(set(ingress[-1]["from"][0]), {"ipBlock"})
                spec = by_name(k.apps.v1.StatefulSet)["clickhouse"]["spec"]["template"]["spec"]
                self.assertEqual(spec["volumes"][-1]["secret"]["secretName"], values["ckReaderSecret"])
                self.assertEqual(len(spec["containers"][0]["volumeMounts"]), 5)
                ingress = ingress[:-1]
            self.assertEqual([(rule["from"][0]["podSelector"]["matchLabels"]["app"],
                               rule["ports"][0]["port"]) for rule in ingress],
                             [("otel-collector", 9000), ("hyperdx", 8123)])
            volumes = by_name(k.core.v1.PersistentVolume)
            self.assertEqual(volumes["telemetry"]["spec"]["persistentVolumeReclaimPolicy"], "Retain")
            native = env == "ultra" and os.environ["CP_RELEASE_BUCKET"] == "ultra-artifacts"
            db = "hyperdx-mongo"
            for resource in (k.apps.v1.StatefulSet, k.core.v1.Service, k.core.v1.Secret, k.core.v1.ConfigMap,
                             k.networking.v1.NetworkPolicy, k.core.v1.PersistentVolume,
                             k.core.v1.PersistentVolumeClaim, gcp.compute.Disk):
                self.assertEqual(db in by_name(resource), native)
            self.assertEqual("hyperdx" in by_name(k.core.v1.Secret), native)
            if native:
                disk = by_name(gcp.compute.Disk)[db]
                self.assertEqual((disk["name"], disk["size"], disk["type"], disk["zone"]),
                                 ("ultra-hyperdx-mongo", 10, "pd-balanced", "us-east5-a"))
                self.assertEqual(volumes[db]["spec"]["persistentVolumeReclaimPolicy"], "Retain")
                self.assertEqual(volumes[db]["spec"]["claimRef"], {"name": db, "namespace": "ultra"})
                self.assertEqual(by_name(k.core.v1.Service)[db]["spec"]["clusterIP"], "None")
                self.assertEqual(rules[db]["spec"]["egress"], [])
                [allow] = rules[db]["spec"]["ingress"]
                self.assertEqual(allow["ports"], [{"protocol": "TCP", "port": 27017}])
                self.assertEqual(allow["from"], [{"podSelector": {"matchLabels": {
                    "app": "hyperdx", "boxlite-channel": "release", "boxlite-pool": "next",
                    "boxlite-stage": "ultra"}}}])
                mongo = by_name(k.apps.v1.StatefulSet)[db]["spec"]
                self.assertEqual(mongo["replicas"], 1)
                self.assertEqual(mongo["selector"], rules[db]["spec"]["podSelector"])
                pod = mongo["template"]["spec"]
                self.assertFalse(pod["automountServiceAccountToken"])
                self.assertTrue(pod["securityContext"]["runAsNonRoot"])
                [container] = pod["containers"]
                self.assertRegex(container["image"], r"^docker[.]io/library/mongo@sha256:[0-9a-f]{64}$")
                self.assertEqual(container["resources"]["requests"], {"cpu": "250m", "memory": "512Mi"})
                self.assertIn("--auth", container["args"])
                self.assertIn("h.auth(", container["readinessProbe"]["exec"]["command"][-1])
                self.assertIn("persistentVolumeClaim", pod["volumes"][0])
                secrets = by_name(k.core.v1.Secret)
                self.assertTrue(secrets[db]["immutable"])
                app = secrets["hyperdx"]
                self.assertEqual(app["metadata"], {"name": "cp-hyperdx", "namespace": "ultra"})
                self.assertEqual(set(app["string_data"]), {"MONGO_URI", "EXPRESS_SESSION_SECRET",
                                                           "TOKEN_ENCRYPTION_KEY"})
                self.assertNotIn("MONGO_URI", records)

    @patch("infra.run.cli")
    def test_single_project_plan_then_apply(self, cli):
        def provider(env, module, args):
            if args[0] == "preview":
                return json.dumps({"steps": [{"op": "update",
                    "urn": "urn:pulumi:dev::cp-alloydb::gcp:alloydb/cluster:Cluster::next"}]})
            return json.dumps(outputs(module))
        cli.side_effect = provider
        result = run.run(request("alloydb"), {}, {})
        self.assertEqual(list(result["completed"]), ["alloydb"])
        self.assertEqual([call.args[1] for call in cli.call_args_list],
                         ["network", "alloydb", "alloydb", "alloydb"])
        self.assertEqual(cli.call_args_list[1].args[2][-1], cli.call_args_list[2].args[2][-1])

    @patch("infra.run.cli")
    def test_no_adoption_or_cross_environment(self, cli):
        with self.assertRaises(ValueError):
            run.run(request("legacy"), {}, {})
        with self.assertRaises(ValueError):
            run.run(request("gke"), {}, {"network": dict(outputs("network"), environment="prod")})
        cli.assert_not_called()
        for target in ("urn:pulumi:dev::mdeploy::gcp:compute/instance:Instance::old",
                       "urn:pulumi:dev::cp-network::gcp:compute/instance:Instance::test"):
            cli.return_value = json.dumps({"steps": [{"op": "create", "urn": target}]})
            with self.assertRaises(RuntimeError):
                run.run(request("network"), {}, {})
            self.assertEqual(cli.call_args.args[2][0], "preview")

    @patch("infra.run.cli")
    def test_no_apply_after_incomplete_or_unsafe_preview(self, cli):
        urn = "urn:pulumi:dev::cp-network::gcp:compute/network:Network::new"
        for preview in ({"changeSummary": {"create": 1}}, {"changeSummary": {"delete": 1}},
                        {"steps": [{"urn": urn, "op": "replace"}]},
                        {"steps": [{"urn": urn, "op": "unknown"}]}):
            cli.return_value = json.dumps(preview)
            with self.assertRaises(RuntimeError):
                run.run(request("network"), {}, {})
            self.assertEqual(cli.call_args.args[2][0], "preview")

    @patch("infra.run.read", side_effect=lambda env, module: outputs(module))
    @patch("infra.run.execute")
    def test_failed_gke_blocks_only_observability_and_resume_rechecks(self, execute, read):
        def apply(env, module, action):
            if module == "gke":
                raise subprocess.CalledProcessError(1, "preview")
            return {"outputs": outputs(module)}
        execute.side_effect = apply
        with self.assertRaises(RuntimeError) as error:
            run.run(request(), {}, {})
        failed = json.loads(str(error.exception))
        self.assertEqual(list(failed["failed"]), ["gke"])
        self.assertEqual(failed["blocked"], ["observability"])
        self.assertEqual(len(failed["completed"]), 4)
        execute.reset_mock()
        execute.side_effect = lambda env, module, action: {"outputs": outputs(module)}
        result = run.run(request(resume=failed), {}, {})
        self.assertEqual(result["status"], "succeeded")
        self.assertEqual(read.call_count, 4)
        self.assertEqual([call.args[1] for call in execute.call_args_list], ["gke", "observability"])


    @patch("infra.run.subprocess.run")
    def test_stack_init_uses_positional_name_without_switching_stacks(self, invoke):
        run.cli("dev", "network", ["stack", "init", "--no-select"])
        self.assertEqual(invoke.call_args.args[0], [
            "pulumi", "stack", "init", "test/cp-network/dev", "--no-select", "--non-interactive"])

    @patch("infra.run.execute")
    @patch("infra.run.cli")
    def test_bootstrap_only_initializes_missing_new_stacks(self, cli, execute):
        execute.return_value = {"changes": {}}
        cli.side_effect = lambda env, key, args: (json.dumps([{"name": run.scope(env, key)}])
            if key == "network" else "[]")
        run.run(request(bootstrap=True), {}, {})
        initialized = {c.args[1] for c in cli.call_args_list if c.args[2][1] == "init"}
        self.assertEqual(initialized, set(run.DEPENDENCIES) - {"network"})
        self.assertEqual(execute.call_count, len(run.DEPENDENCIES))
        with self.assertRaises(ValueError):
            run.run(request("gke", bootstrap=True), {}, {})
