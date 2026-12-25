"""Local CLI timing. Use the actual planner with deterministic, offline I/O."""
import contextlib
import io
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch
import uuid

from cpctrl import cli
from release import plan
from test_cpctrl import Pool
from test_ultra import artifact, stacks

SCENARIOS = ("P0", "P1", "P2")


def sample(case, root):
    service, checksum = artifact()
    table = stacks()
    scope = ["--env", "ultra", "--region", "us-east5", "--output", "json"]
    argv = {"P0": ["status"], "P1": ["plan", "api", "deploy", "--tag", service["tag"],
            "--sha256", checksum, "--replicas", "1"], "P2": ["plan", "network", "apply"]}[case]
    manifest = json.loads(Path("target/cp-ops/ops.json").read_bytes())
    pin = Path("target/cp-ops/cpctrl.tar.gz.sha256").read_text().split()[0]
    env = dict(CP_OPS_SHA256=pin, CP_OPS_COMMIT=manifest["commit"], CP_OPS_PYTHON=manifest["python"],
               CP_STATE_ROOT=str(root), CP_ENVIRONMENT="ultra", CP_REGION="us-east5",
               CP_RELEASE_IDENTITY="ultra-release@example-ultra.iam.gserviceaccount.com",
               CP_INFRA_IDENTITY="ultra-infra@example-ultra.iam.gserviceaccount.com",
               CP_OPS_COST_LIMIT_USD="0", CP_OPS_ACTOR="local", CP_OPS_SESSION="bench",
               CP_GCP_PROJECT="example-ultra", CP_PULUMI_ORG="local")
    def pulumi(environment, module, args):
        if environment != "ultra" or module != "network" or args[0] != "preview":
            raise AssertionError("unexpected Pulumi call")
        return '{"changeSummary":{"same":1}}'

    with contextlib.ExitStack() as stack:
        stack.enter_context(patch.dict(os.environ, env, clear=True))
        stack.enter_context(patch.object(plan, "TRUST", root))
        stack.enter_context(patch("release.engine.Clients.scaler", side_effect=Pool().scaler))
        stack.enter_context(patch("release.dispatch.source", return_value=("c"*40, "d"*64)))
        stack.enter_context(patch("release.candidate.download", return_value=(None, service)))
        stack.enter_context(patch("infra.run.outputs", side_effect=lambda env, keys: {k: table[k] for k in keys}))
        stack.enter_context(patch("infra.run.cli", side_effect=pulumi))
        cluster = stack.enter_context(patch("jobs.components.Cluster")).return_value
        cluster.get.return_value = None
        output = stack.enter_context(patch.object(cli, "emit", wraps=cli.emit))
        stream = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
        start = time.monotonic_ns()
        code = cli.main(scope + argv)
        elapsed = (time.monotonic_ns() - start) / 1e6
        result = json.loads(stream.getvalue())
        if code or cluster.apply.called or result["status"] != ("VERIFIED" if case == "P0" else "PLANNED"):
            raise RuntimeError(result)
        if case == "P1":
            if output.call_args.args[0]["facts"]["target"]["image"] != service["images"]["api"]:
                raise AssertionError("wrong API image")
            if result["facts"]["target"]["image"] != "[redacted]":
                raise AssertionError("unmasked project in image")
        if case == "P2" and result["facts"]["target"]["completed"]["network"]["changes"] != {"same": 1}:
            raise AssertionError("wrong preview")
        return elapsed


def run():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        (root / "ultra").mkdir()
        marker = str(uuid.uuid4())
        for name in ("state-id", ".state-id"):
            (root / "ultra" / name).write_text(marker)
        for case in SCENARIOS:
            for mode in ("process", "in-process"):
                samples = []
                for _ in range(33):
                    if mode == "in-process":
                        samples.append(sample(case, root))
                    else:
                        start = time.monotonic_ns()
                        subprocess.run([sys.executable, "-B", __file__, case, str(root)], check=True)
                        samples.append((time.monotonic_ns() - start) / 1e6)
                measured = sorted(samples[3:])
                print(json.dumps(dict(case=case, mode=mode, units="ms", pilot=samples[:3],
                                      samples=samples[3:], p50=measured[14],
                                      p95=measured[math.ceil(.95 * 30) - 1], maximum=measured[-1])), flush=True)


if __name__ == "__main__":
    if len(sys.argv) == 1:
        run()
    else:
        sample(sys.argv[1], Path(sys.argv[2]))
