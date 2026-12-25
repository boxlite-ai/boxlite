"""Compatibility interface for existing next-pool release callers."""
import argparse
import json
import os

from infra import run as infra
from release import candidate, engine
from release.dispatch import REQUIRED_STACKS, bind, perform
from release.state import check_pause, transaction, validate


def main():
    parser = argparse.ArgumentParser()
    for field in ("environment", "component", "action", "request-id", "release-id", "tag", "sha256"):
        parser.add_argument("--" + field, required=True)
    parser.add_argument("--options", type=json.loads, default={})
    request = vars(parser.parse_args())
    if request["environment"] == "ultra":
        # Preserve old parameters, never let this route bypass a signed plan.
        from cpctrl.cli import compat
        return compat(request, os.environ["CP_REGION"])
    print(json.dumps(engine.legacy(request)))


if __name__ == "__main__":
    raise SystemExit(main())
