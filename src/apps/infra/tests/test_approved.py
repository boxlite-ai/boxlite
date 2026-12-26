"""Approval binds a Pulumi change, including its input values and stack graph."""
import json
import os
from unittest import TestCase
from unittest.mock import patch

from infra import capacity, run
from test_infra import environment, ultra_outputs
from test_ultra import operation


def step(resource, old, new, module="gke"):
    return dict(op="update", urn=f"urn:pulumi:ultra::cp-{module}::{resource}",
                oldState={"inputs": old}, newState={"inputs": new})


def nodes(count):
    return step(capacity.NODE, {"autoscaling": {"totalMaxNodeCount": 2}},
                {"autoscaling": {"totalMaxNodeCount": count}})


@patch.dict(os.environ, environment("ultra"))
class Approval(TestCase):
    @patch("infra.run.cli")
    def test_new_stacks_require_separate_approval_and_no_cloud_writes(self, cli):
        stacks = set()

        def provider(env, module, args):
            if args[1] == "ls":
                return json.dumps([dict(name=run.scope(env, k)) for k in stacks])
            if args[1] == "init":
                stacks.add(module)
            else:
                self.assertEqual(args[1], "output")
            return "{}"

        cli.side_effect = provider
        op = operation("gke", bootstrap=True)
        approved = run.preview(dict(op, action="preview"))
        self.assertEqual(approved["missing"], ["gke", "network"])
        self.assertFalse(stacks)
        for altered in (dict(approved, missing=["network"]), dict(approved, release_id="another")):
            with self.assertRaises(ValueError):
                run.run(dict(op, approved_preview=altered), {}, {})
            self.assertFalse(stacks)
        result = run.run(dict(op, approved_preview=approved), {}, {})
        self.assertEqual(result["status"], "initialized")
        self.assertEqual(stacks, {"gke", "network"})
        self.assertEqual(run.reconcile(op, approved)["status"], "VERIFIED")
        with self.assertRaisesRegex(ValueError, "catalog changed"):
            run.run(dict(op, approved_preview=approved), {}, {})
        with self.assertRaisesRegex(ValueError, "prerequisites"):
            run.preview(dict(op, action="preview"))
        self.assertFalse(any(c.args[2][0] == "up" for c in cli.call_args_list))

    @patch("infra.run.cli")
    def test_uncertain_update_uses_matching_checkpoint_and_never_reapplies(self, cli):
        op = operation("gke")
        history = dict(kind="update", message="cpctrl/r", result="succeeded")
        pending = True
        refreshed = False

        def provider(env, module, args):
            if args[0] == "preview":
                if "--refresh" in args:
                    return json.dumps(dict(changeSummary={"same": 1}) if refreshed else dict(steps=[nodes(3)]))
                return json.dumps(dict(steps=[nodes(3)]))
            if args[0] == "up":
                self.assertIn("cpctrl/r", args)
                raise TimeoutError("reply lost")
            if args[1] == "history":
                return json.dumps([history])
            if args[1] == "export":
                return json.dumps(dict(deployment=dict(resources=[{}], pending_operations=[{}] if pending else [])))
            return json.dumps(ultra_outputs(module))

        cli.side_effect = provider
        approved = run.preview(dict(op, action="preview"))
        update = dict(op, approved_preview=approved)
        with self.assertRaises(RuntimeError) as error:
            run.run(update, {}, {})
        receipt = json.loads(str(error.exception))
        self.assertEqual(receipt["uncertain"], ["gke"])
        resume = dict(update, options={"resume": receipt})
        with self.assertRaises(run.UnconfirmedApply):
            run.run(resume, {}, {})
        pending = False
        self.assertEqual(run.reconcile(op, approved)["status"], "UNKNOWN")
        refreshed = True
        history["message"] = "cpctrl/foreign"
        self.assertEqual(run.reconcile(op, approved)["status"], "UNKNOWN")
        history["message"] = "cpctrl/r"
        self.assertEqual(run.reconcile(op, approved)["status"], "VERIFIED")
        self.assertEqual(run.run(resume, {}, {})["status"], "succeeded")
        self.assertEqual(sum(c.args[2][0] == "up" for c in cli.call_args_list), 1)

    @patch("infra.run.cli")
    def test_equal_summary_and_urn_do_not_authorize_changed_inputs(self, cli):
        count = 3

        def provider(env, module, args):
            if args[0] == "preview":
                return json.dumps(dict(steps=[nodes(count)], changeSummary={"update": 1}))
            return json.dumps(ultra_outputs(module))

        cli.side_effect = provider
        op = operation("gke")
        approved = json.loads(json.dumps(run.preview(dict(op, action="preview"))))
        count = 8
        with self.assertRaisesRegex(RuntimeError, "preview changed"):
            run.run(dict(op, approved_preview=approved), {}, {})
        self.assertFalse(any(c.args[2][0] == "up" for c in cli.call_args_list))
        count = 3
        run.run(dict(op, approved_preview=approved), {}, {})
        self.assertEqual(sum(c.args[2][0] == "up" for c in cli.call_args_list), 1)

    @patch("infra.run.cli")
    def test_confirmation_checks_refresh_identity_without_repeating_update(self, cli):
        resource = nodes(3)
        urn = resource["urn"]
        item = dict(urn=urn, id="pool", type=capacity.NODE.split("::")[0],
                    inputs=resource["newState"]["inputs"])
        refresh = dict(op="refresh", urn=urn, oldState=item, newState=item)
        stack = dict(urn="urn:pulumi:ultra::cp-gke::pulumi:pulumi:Stack::root",
                     type="pulumi:pulumi:Stack")
        root = dict(op="refresh", urn=stack["urn"], oldState=stack, newState=stack)

        def confirm(steps, summary=None, checkpoint=None):
            cli.side_effect = [
                json.dumps([dict(kind="update", message="cpctrl/r", result="succeeded")]),
                json.dumps(dict(deployment=dict(resources=checkpoint or [item, stack]))),
                json.dumps(dict(steps=steps, changeSummary=summary or {"same": 2})),
                json.dumps(ultra_outputs("gke")),
            ]
            return run.confirm("ultra", "gke", "r")

        self.assertEqual(confirm([root, refresh]), ultra_outputs("gke"))
        for change in (dict(id="another"), dict(inputs={}), dict(delete=True)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                confirm([dict(refresh, newState=dict(item, **change))])
        for steps in ([root], [refresh, refresh], [dict(refresh, newState=None)],
                      [dict(refresh, urn=urn + "-foreign")]):
            with self.assertRaises(ValueError):
                confirm(steps)
        with self.assertRaises(ValueError):
            confirm([refresh], {"update": 1})
        with self.assertRaises(ValueError):
            confirm([refresh], checkpoint=[dict(item, id="other")])
        with self.assertRaises(ValueError):
            confirm([refresh], checkpoint=[dict(item, inputs={"unrelated": True})])
        self.assertIsNone(confirm([refresh, resource]))
        self.assertFalse(any(c.args[2][0] == "up" for c in cli.call_args_list))

    def test_refresh_limits_external_references_to_the_declared_stack(self):
        name = run.scope("ultra", "network")
        kind = "pulumi:pulumi:StackReference"
        urn = f"urn:pulumi:ultra::cp-gke::{kind}::{name}"
        ref = dict(urn=urn, id=name, type=kind, inputs={"name": name}, external=True)

        def check(before, after, checkpoint=ref):
            refresh = dict(op="refresh", urn=urn, oldState=before, newState=after)
            run._check_refresh("gke", [refresh], {"same": 1}, [checkpoint])

        check(ref, ref)
        for change in (dict(type="gcp:compute/network:Network"), dict(external=False),
                       dict(inputs={"name": "other"}), dict(id="other"), dict(delete=True)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check(ref, dict(ref, **change))
        for other in (name.replace("/ultra", "/other"), "foreign/cp-network/ultra",
                      run.scope("ultra", "alloydb")):
            bad = dict(ref, id=other, inputs={"name": other})
            with self.subTest(other=other), self.assertRaises(ValueError):
                check(bad, bad, bad)
        cloud = dict(ref, type="gcp:compute/network:Network")
        with self.assertRaises(ValueError):
            check(cloud, cloud, cloud)

    def test_refresh_only_normalizes_encrypted_inputs_at_known_paths(self):
        signature = "4dabf18193072939515e22adb298388d"
        secret = {signature: "1b47061264138c4ac30d75fd1eb44270", "ciphertext": "example"}
        for kind, field in run._SECRET_FIELDS.items():
            module = "observability" if kind.startswith("kubernetes:") else "alloydb"
            urn = f"urn:pulumi:ultra::cp-{module}::{kind}::example"

            def item(value):
                for key in reversed(field):
                    value = {key: value}
                return dict(urn=urn, type=kind, id="example", inputs=dict(value, other="same"))

            def check(expected, live, **extra):
                step = dict(op="refresh", urn=urn, oldState=live, newState=live, **extra)
                run._check_refresh(module, [step], {"same": 1}, [expected])

            with self.subTest(kind=kind):
                saved, masked = item(secret), item("[secret]")
                check(saved, masked)
                self.assertEqual(saved, item(secret))
                for invalid in ("plain", {signature: "invalid", "ciphertext": "example"},
                                dict(secret, ciphertext=""), dict(secret, extra=True)):
                    with self.assertRaises(ValueError):
                        check(item(invalid), masked)
                with self.assertRaises(ValueError):
                    check(saved, masked, detailedDiff={field[0]: {"kind": "update"}})
                with self.assertRaises(ValueError):
                    check(saved, item("other"))
                masked["inputs"]["other"] = "changed"
                with self.assertRaises(ValueError):
                    check(saved, masked)

    @patch("infra.run.cli")
    def test_refresh_confirmation_never_authorizes_apply(self, cli):
        with self.assertRaisesRegex(ValueError, "read-only preview"):
            run.execute("ultra", "gke", "apply", checkpoint=[{}], refresh=True)
        cli.assert_not_called()

    def test_resource_update_only_changes_selected_field(self):
        capacity.check_scope([nodes(3)], {"node_limit": 3})
        cache = step(capacity.CACHE, {"shardCount": 1}, {"shardCount": 2}, "valkey")
        capacity.check_scope([cache], {"shards": 2})
        db = step(capacity.READER, {"readPoolConfig": {"nodeCount": 1}},
                  {"readPoolConfig": {"nodeCount": 2}}, "alloydb")
        capacity.check_scope([db], {"read_nodes": 2})
        for changed in (dict(nodes(3), op="create"), nodes(4), {}, cache):
            with self.assertRaises(ValueError):
                capacity.check_scope([changed] if changed else [], {"node_limit": 3})
        with self.assertRaises(ValueError):
            capacity.check_scope([step(capacity.DISK, {"size": 110}, {"size": 100}, "observability")],
                                 {"storage_gib": 100})
        drift = nodes(3)
        drift["newState"]["inputs"]["name"] = "unrelated"
        with self.assertRaises(ValueError):
            capacity.check_scope([drift], {"node_limit": 3})

    @patch("infra.run.cli")
    def test_no_config_override_and_no_mixed_resizing(self, cli):
        for opts in ({"node_limit": True}, {"node_limit": 1}, {"node_limit": 3, "shards": 1}):
            with self.assertRaises(ValueError):
                capacity.plan("ultra", "gke", "resize", opts)
        cli.assert_not_called()
        cli.side_effect = [json.dumps(ultra_outputs("network")), '{"cp:nodeLimit":{"value":"2"}}']
        with self.assertRaisesRegex(ValueError, "CONFIG_CHANGE_REQUIRED"):
            capacity.plan("ultra", "gke", "resize", {"node_limit": 3})
        self.assertEqual(cli.call_count, 2)
