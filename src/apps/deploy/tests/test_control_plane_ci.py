"""Check the local test selection and the final Actions gate without starting services."""
from contextlib import nullcontext
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from local import stack

with patch.dict(sys.modules, stack=stack):
    from local import run


class ControlPlaneCI(TestCase):
    def test_redis_reuses_workspace_selection_and_checks_each_target(self):
        calls = []

        def record(cmd, *, env, stdout, **kwargs):
            if env["CP_VALKEY_URL"] == "redis" and "CP_RESTART_DIR" not in env:
                calls.append(cmd)
            stdout.write("test result: ok. 1 passed\n")
            return subprocess.CompletedProcess(cmd, 0)

        endpoints = dict(CP_DATABASE_URL="db", CP_REDIS_URL="redis", CP_VALKEY_URL="valkey",
                         CP_OTLP_URL="collector", CP_CLICKHOUSE_URL="clickhouse")
        with (TemporaryDirectory() as tmp, patch.object(run, "GROUP", "all"),
              patch.object(run, "local_daemon", return_value="unix:///docker.sock"),
              patch.object(run, "read_endpoints", return_value=endpoints),
              patch.object(run.Project, "restart_proxy", side_effect=lambda _: nullcontext()),
              patch.object(subprocess, "run", side_effect=record)):
            project = run.Project("boxlite-cp-0123456789abcdef", "all")
            project.path = Path(tmp)
            project.integration(check=True)
        targets = ["admission", "alignment", "commerce", "sdk_runner_flow", "box_lifecycle"]
        self.assertEqual(calls, [
            ["make", "cp-test", f"CP_TEST_ARGS=--test {name} -- --ignored"] for name in targets
        ])

    def test_pull_uses_the_selected_stack_without_starting_it(self):
        with (patch.object(run, "GROUP", "database"), patch.object(run, "execute") as execute,
              patch.object(run, "local_daemon"), patch.object(run.Project, "start") as start):
            run.main("cp-local-pull")
        start.assert_not_called()
        cmd = execute.call_args.args[0]
        self.assertIn("pull", cmd)
        self.assertNotIn("up", cmd)
        services = json.loads(execute.call_args.kwargs["stdin"])["services"]
        self.assertEqual(list(services), ["db"])
        self.assertEqual(services["db"]["image"], stack.IMAGES["db"])

    def test_check_requires_success_from_all_workers(self):
        source = (stack.HERE.parents[2] / ".github/workflows/control-plane.yml").read_text()
        gate = source.split("\n  check:\n")[1].split("\n\n")[0]
        self.assertIn("if: always()", gate)
        self.assertIn("needs: [privacy, workspace, peers, pulumi, scaling]", gate)
        self.assertIn("join(needs.*.result, ',')", gate)
        command = gate.split("run: |\n", 1)[1].strip()
        for result in ("success", "failure", "cancelled", "skipped", ""):
            with self.subTest(result=result):
                results = ",".join(["success", result, "success", "success", "success"])
                status = subprocess.run(["bash", "-ec", command], env={"RESULTS": results})
                self.assertEqual(status.returncode == 0, result == "success")
