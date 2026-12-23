"""Require both a real GLOP solve and an isolated Envoy-backed replay."""
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import uuid

ROOT = Path(__file__).resolve().parents[3]


def glop():
    solver = ROOT / "src/apps/autoscaler/src/solver/glop.py"
    # macOS may spend several seconds verifying the native wheel on first import.
    # Keep this separate from the deadline for the actual solve.
    subprocess.run([sys.executable, "-I", "-c", "from ortools.linear_solver import pywraplp"],
                   check=True, timeout=60)
    model = dict(slots=15, minimum=15, need=[30, 15, 15], remaining={"ip": 15},
                 machines=[dict(limit=10, size=[2, 1, 1], cost=c, charges={"ip": 1})
                           for c in (1, 2)])
    result = subprocess.run([sys.executable, "-I", str(solver)], input=json.dumps(model),
                            text=True, stdout=subprocess.PIPE, check=True, timeout=10)
    if not all(math.isclose(x, y, rel_tol=1e-10) for x, y in zip(json.loads(result.stdout), [10, 5], strict=True)):
        raise RuntimeError("GLOP did not honor cost, limits and shared IP capacity")


def replay():
    env = dict(os.environ, CP_GROUP="autoscaler",
               CP_RUN_DIR=str(ROOT / "target/cp-local" / f"scaler-policy-{uuid.uuid4()}"))
    try:
        for task in ("cp-local-up", "cp-integration"):
            subprocess.run(["make", task], cwd=ROOT, env=env, check=True)
    finally:
        subprocess.run(["make", "cp-local-down"], cwd=ROOT, env=env, check=True)


errors = []
for check in (glop, replay):
    try:
        check()
    except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as exc:
        errors.append(f"{check.__name__}: {exc}")
if errors:
    sys.exit("\n".join(errors))
