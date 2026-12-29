"""A shared project must not permit the new pool to manage an existing stage."""
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from infra import isolation, run
from test_infra import environment, request, ultra_outputs


def operation(target="runner-infra", **options):
    return dict(request(target, **options), environment="ultra", release_id="release")


@patch.dict(os.environ, environment("ultra"))
class Ultra(TestCase):
    def test_stack_catalog_accepts_partial_environment_with_complete_dependencies(self):
        with TemporaryDirectory() as tmp, patch.object(run, "ROOT", Path(tmp)), \
                patch.object(run, "DEPENDENCIES", {"network": (), "cloud": ("network",)}):
            def declare(project, name):
                folder = Path(tmp) / project
                folder.mkdir(exist_ok=True)
                (folder / "Pulumi.yaml").write_text(f"name: cp-{project}\n")
                (folder / f"Pulumi.{name}.yaml").write_text(f"config:\n  cp:environment: {name}\n")

            declare("network", "ultra")
            declare("cloud", "stage")
            with self.assertRaisesRegex(ValueError, "dependency"):
                run.discover()
            declare("network", "stage")
            self.assertEqual(run.discover(), [
                ("stage", "cloud"), ("stage", "network"), ("ultra", "network")])
            with self.assertRaises(ValueError):
                run.scope("ultra", "cloud")

            # Unrelated unreadable directories must not change release discovery.
            unrelated = Path(tmp) / "unrelated"
            unrelated.mkdir()
            scan = os.scandir

            def deny_unrelated(path):
                if Path(path) == unrelated:
                    raise PermissionError
                return scan(path)

            with patch("os.scandir", deny_unrelated), patch("infra.run.cli") as cli:
                cli.return_value = json.dumps(ultra_outputs("network"))
                self.assertEqual(run.scope("ultra", "network"), "test/cp-network/ultra")
                self.assertEqual(run.outputs("ultra"), {"network": ultra_outputs("network")})
                cli.assert_called_once_with("ultra", "network", ["stack", "output", "--json"])

    @patch("infra.run.subprocess.run")
    def test_reject_project_identity_or_stage_before_cli(self, invoke):
        for key, value in (("CP_GCP_PROJECT", "other-project"),
                           ("CP_INFRA_IDENTITY", "stage-infra" + isolation.DOMAIN),
                           ("CP_INFRA_IDENTITY", ""), ("CP_ENVIRONMENT", "stage")):
            with self.subTest(key=key), patch.dict(os.environ, {key: value}), self.assertRaises(ValueError):
                run.execute("ultra", "network", "apply")
        invoke.assert_not_called()

    @patch("infra.run.cli")
    def test_disallow_project_admin_foreign_identity_and_import_even_in_ultra_stack(self, cli):
        network = "gcp:compute/network:Network"
        for kind, inputs, state in (
                ("gcp:projects/iAMMember:IAMMember", {}, {}),
                ("gcp:osconfig/osPolicyAssignment:OsPolicyAssignment", {}, {}),
                ("gcp:compute/instance:Instance", {}, {}),
                ("kubernetes:core/v1:Service", {"metadata": {"namespace": "cp-stage"}}, {}),
                ("pulumi:providers:gcp", {"impersonateServiceAccount": "dev" + isolation.DOMAIN}, {}),
                (network, {"project": "foreign"}, {}),
                (network, {"name": "cp-stage"}, {}),
                (network, {}, {"importID": "known-vpc"}),
        ):
            step = dict(op="create", urn=f"urn:pulumi:ultra::cp-network::{kind}::entry",
                        newState=dict(state, inputs=inputs))
            cli.return_value = json.dumps({"steps": [step]})
            with self.subTest(kind=kind), self.assertRaises(ValueError):
                run.execute("ultra", "network", "apply")
            self.assertEqual(cli.call_args.args[2][0], "preview")
        self.assertTrue(all(c.args[2][0] == "preview" for c in cli.call_args_list))

    @patch("infra.run.cli")
    def test_preview_never_initializes_or_updates(self, cli):
        cli.return_value = json.dumps({"steps": [dict(op="create",
            urn="urn:pulumi:ultra::cp-network::gcp:compute/network:Network::network",
            newState=dict(inputs=dict(name="ultra", project=isolation.PROJECT)))]})
        op = dict(operation("network", bootstrap=True), action="preview")
        result = run.run(op, {}, {})
        self.assertEqual(result["selected"], ["network"])
        self.assertEqual(cli.call_count, 1)
        self.assertEqual(cli.call_args.args[2][0], "preview")

    @patch("infra.run.cli")
    def test_read_only_requested_modules_and_validate_actual_resource_identity(self, cli):
        cli.side_effect = lambda env, key, args: json.dumps(ultra_outputs(key))
        self.assertEqual(run.outputs("ultra", ["gke"]), {"gke": ultra_outputs("gke")})
        self.assertEqual(cli.call_count, 1)
        for key, replacement in (
                ("network", {"subnet_id": "projects/example-ultra/regions/us-east5/subnetworks/cp-stage"}),
                ("network", {"network": "cp-dev"}),
                ("valkey", {"instance": "cp-dev-valkey"}),
                ("gke", {"namespace": "cp-stage"}),
                ("gke", {"api": "https://api.stage.internal:8443"}),
                ("runner-infra", {"bucket": "stage-releases"}),
                ("runner-infra", {"template": "cp-dev-runner-v1"}),
        ):
            with self.subTest(key=key), self.assertRaises(ValueError):
                run.validate("ultra", key, dict(ultra_outputs(key), **replacement))

    def test_reject_cross_channel_template_images(self):
        root = "projects/example-ultra/global/images/"
        for bucket, image in (("ultra-artifacts", "ultra-mock-system"),
                              ("ultra-mock-artifacts", "ultra-system"),
                              ("ultra-artifacts", "cp-stage-system")):
            with self.assertRaises(ValueError):
                isolation.check_disk(bucket, root + image)
        isolation.check_disk("ultra-artifacts", root + "ultra-system")

    @patch("infra.run.cli")
    @patch("infra.run.execute")
    def test_partial_bootstrap_creates_only_required_stacks(self, execute, cli):
        cli.return_value = "[]"
        execute.side_effect = lambda env, key, action: {"outputs": ultra_outputs(key)}
        result = run.run(operation(bootstrap=True), {}, {})
        self.assertEqual(result["selected"], ["network", "runner-infra"])
        self.assertEqual([c.args[1] for c in execute.call_args_list], ["network", "runner-infra"])
        self.assertEqual([c.args[1] for c in cli.call_args_list if c.args[2][1] == "init"],
                         ["network", "runner-infra"])
        self.assertEqual({c.args[0] for c in cli.call_args_list}, {"ultra"})

    @patch("infra.run.cli")
    @patch("infra.run.execute")
    def test_existing_dependencies_are_verified_but_not_reapplied(self, execute, cli):
        def reply(env, key, args):
            if args[1] == "ls":
                return json.dumps([{"name": run.scope(env, key)}])
            return json.dumps(ultra_outputs(key))

        cli.side_effect = reply
        execute.return_value = {"outputs": {}}
        result = run.run(operation("observability", bootstrap=True), {}, {})
        execute.assert_called_once_with("ultra", "observability", "apply")
        self.assertEqual(result["selected"], ["gke", "network", "observability"])
        for key in ("network", "gke"):
            self.assertTrue(result["completed"][key]["reused"])
        self.assertTrue(all(c.args[2][1] in ("ls", "output") for c in cli.call_args_list))

    @patch("infra.run.cli")
    @patch("infra.run.execute")
    def test_partial_bootstrap_receipt_is_bound_and_rechecked(self, execute, cli):
        cli.return_value = "[]"
        execute.side_effect = [{"outputs": ultra_outputs("network")}, ValueError("missing image")]
        with self.assertRaises(RuntimeError) as error:
            run.run(operation(bootstrap=True), {}, {})
        failure = json.loads(str(error.exception))
        replay = operation(bootstrap=True, resume=failure)
        cli.reset_mock()
        execute.reset_mock()
        for field, value in (("component", "alloydb"), ("release_id", "other"), ("sha256", "a"*64)):
            with self.assertRaises(ValueError):
                run.run(dict(replay, **{field: value}), {}, {})
        cli.assert_not_called()
        cli.return_value = json.dumps(dict(ultra_outputs("network"), changed=True))
        with self.assertRaisesRegex(ValueError, "changed"):
            run.run(replay, {}, {})
        self.assertEqual(cli.call_args.args[2][1], "output")
        execute.assert_not_called()
        cli.side_effect = [json.dumps(ultra_outputs("network")),
                           json.dumps([{"name": run.scope("ultra", "runner-infra")}])]
        execute.side_effect = [{"outputs": ultra_outputs("runner-infra")}]
        result = run.run(replay, {}, {})
        self.assertEqual(result["status"], "succeeded")
        execute.assert_called_once_with("ultra", "runner-infra", "apply")
