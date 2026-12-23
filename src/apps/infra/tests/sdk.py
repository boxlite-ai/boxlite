"""Run the actual Pulumi SDK with an in-process mock monitor, without a backend."""
import asyncio
import gc
import os
from pathlib import Path
import runpy
import subprocess
import sys

import pulumi
import yaml

from test_infra import environment, ultra_outputs
from infra import run


class Monitor(pulumi.runtime.Mocks):
    def __init__(self, environment):
        self.environment = environment
        self.resources = set()

    def call(self, args):
        if "getProject" not in args.token:
            raise AssertionError(args.token)
        project = os.environ["CP_GCP_PROJECT"]
        return {"number": "123456", "projectId": project, "name": project}

    def new_resource(self, args):
        t = args.typ
        self.resources.add(t)
        outputs = dict(args.inputs)
        if t == "pulumi:pulumi:StackReference":
            upstream = outputs["name"].split("/")[1].removeprefix("cp-")
            outputs["outputs"] = dict(
                environment=self.environment, project="example-next", region="us-east5",
                module=upstream, network_id="net", network="network", subnet="subnet",
                subnet_id="sub", psc_subnet_id="psc", cidr="10.0.0.0/16", pod_cidr="10.1.0.0/16",
                private_dns="test", endpoint="10.0.0.5", certificate="Y2E=")
            if self.environment == "ultra":
                outputs["outputs"] = ultra_outputs(upstream)
        if t.startswith("gcp:memorystore/instance"):
            discovery = dict(ipAddress="10.1.2.3", port=6379, connectionType="CONNECTION_TYPE_DISCOVERY")
            outputs["endpoints"] = [{"connections": [{"pscAutoConnection": discovery}]}]
        if t.startswith("gcp:container/cluster"):
            outputs.update(endpoint="10.0.0.5", masterAuth={"clusterCaCertificate": "Y2E="})
        if t.startswith("gcp:"):
            outputs.setdefault("name", args.name)
            if "serviceaccount" in t:
                outputs["email"] = "dummy@example.com"
            if "compute/address" in t:
                outputs["address"] = "10.0.0.1"
        if t.startswith("random:"):
            outputs["result"] = "local"
        return args.name + "-id", outputs


def check_stack(module, env):
    os.environ.update(environment(env))
    run.scope(env, module)
    folder = run.ROOT / module
    monitor = Monitor(env)
    pulumi.runtime.set_mocks(monitor, project="cp-" + module, stack=env, preview=False, organization="test")
    config = yaml.safe_load((folder / f"Pulumi.{env}.yaml").read_bytes())["config"]
    pulumi.runtime.set_all_config({k: str(v).lower() if isinstance(v, bool) else str(v)
                                   for k, v in config.items()})

    @pulumi.runtime.test
    def check():
        runpy.run_path(str(folder / "__main__.py"))
        return pulumi.Output.from_input(True)

    check()
    if env == "ultra":
        for kind in monitor.resources:
            if kind.startswith(("gcp:projects/", "gcp:billing/")) or "IAM" in kind:
                raise AssertionError("unexpected shared-project administration")
    elif "gcp:billing/budget:Budget" not in monitor.resources:
        raise AssertionError("missing environment budget")
    print(module, env, "ok")


if __name__ == "__main__":
    if len(sys.argv) == 1:
        # A Python Pulumi runtime and its pending outputs are process-global.
        for env, component in run.discover():
            subprocess.run([sys.executable, "-B", str(Path(__file__)), component, env], check=True)
    else:
        # Pulumi uses the current event loop synchronously. Close it with
        # its executor before interpreter finalization tears down the sockets.
        with asyncio.Runner():
            check_stack(*sys.argv[1:])
        # Also finalize the mock monitor's worker-thread loops while their
        # socket pairs are still valid on macOS.
        gc.collect()
