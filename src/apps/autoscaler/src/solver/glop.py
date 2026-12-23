"""Run with python3 -I and ortools installed in that interpreter's environment."""

import json
import sys

from ortools.linear_solver import pywraplp


def solve(model):
    solver = pywraplp.Solver.CreateSolver("GLOP")
    solver.SetTimeLimit(1000)
    machines = model["machines"]
    counts = [solver.NumVar(0, m["limit"], "") for m in machines]
    solver.Add(solver.Sum(counts) <= model["slots"])
    solver.Add(solver.Sum(counts) >= model["minimum"])
    for i, need in enumerate(model["need"]):
        if need:
            # Normalize bytes and CPU to comparable magnitudes.
            solver.Add(solver.Sum(n * (m["size"][i] / need)
                                  for n, m in zip(counts, machines)) >= 1)
    for key, budget in model["remaining"].items():
        solver.Add(solver.Sum(n * (m["charges"].get(key, 0) / max(1, budget))
                              for n, m in zip(counts, machines)) <= min(1, budget))
    solver.Minimize(solver.Sum(n * m["cost"] for n, m in zip(counts, machines)))
    if solver.Solve() != pywraplp.Solver.OPTIMAL:
        return None
    return [n.solution_value() for n in counts]


json.dump(solve(json.load(sys.stdin)), sys.stdout, allow_nan=False)
