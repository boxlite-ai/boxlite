"""Check actual Cargo package names, including renamed and indirect dependencies."""

import json
import subprocess
import sys

LIBRARIES = {
    "cp-contracts", "cp-common", "cp-rpc", "cp-database",
    "cp-valkey", "cp-pubsub", "cp-storage", "cp-http",
}
NETWORK = {"reqwest", "hyper", "redis", "deadpool", "rusqlite", "r2d2", "bb8"}
SERVICES = {"cp-audit", "cp-runner", "cp-api", "cp-autoscaler"}


def violations(package, dependencies):
    invalid = set()
    for dep in dependencies - {package}:
        if package == "boxlite" and dep.startswith("cp-"):
            invalid.add(dep)
        if package in LIBRARIES and dep.startswith("cp-") and dep not in LIBRARIES:
            invalid.add(dep)
        if package == "cp-contracts" and (dep.startswith(("cp-", "sqlx", "deadpool-"))
                                          or dep in NETWORK):
            invalid.add(dep)
        if package == "cp-runner" and (dep == "cp-database" or dep.startswith("sqlx")):
            invalid.add(dep)
        if package == "cp-autoscaler" and dep in {"cp-pubsub", "cp-storage"}:
            invalid.add(dep)
        if package in SERVICES and dep in SERVICES:
            invalid.add(dep)
    return invalid


def main():
    workspace = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]))
    members = {pkg["name"] for pkg in workspace["packages"]}
    missing = (LIBRARIES | SERVICES) - members
    if missing:
        sys.exit(f"Missing workspace members: {sorted(missing)}")

    for package in sorted(LIBRARIES | SERVICES | {"boxlite"}):
        # Ignore test-only simulated peers. Check both normal and build edges.
        tree = subprocess.check_output([
            "cargo", "tree", "--locked", "-p", package, "--prefix", "none",
            "--format", "{p}", "--edges", "normal,build",
        ] + (["--no-default-features", "--features", "rest"] if package == "boxlite" else []),
            text=True)
        deps = {line.split()[0] for line in tree.splitlines() if line}
        if package not in deps:
            sys.exit(f"Empty or invalid Cargo graph for {package}")
        disallowed = violations(package, deps)
        if disallowed:
            sys.exit(f"{package} depends on forbidden packages: {sorted(disallowed)}")
        print(f"{package} -> {', '.join(sorted((deps & LIBRARIES) - {package}))}", flush=True)
        if package in LIBRARIES:
            subprocess.run(["cargo", "build", "--locked", "-p", package, "--lib"], check=True)
            subprocess.run(["make", "cp-test", f"CRATE={package}", "CP_TEST_ARGS="], check=True)


if __name__ == "__main__":
    main()
