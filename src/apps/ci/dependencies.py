"""Check actual Cargo package names, including renamed and indirect dependencies."""

import json
from pathlib import Path
import subprocess
import sys

MANIFEST = "src/apps/Cargo.toml"
LIBRARIES = {
    "cp-contracts", "cp-common", "cp-rpc", "cp-database",
    "cp-valkey", "cp-pubsub", "cp-storage", "cp-http",
    "cp-commerce",
}
NETWORK = {"reqwest", "hyper", "redis", "deadpool", "rusqlite", "r2d2", "bb8"}
SERVICES = {"cp-audit", "cp-runner", "cp-api", "cp-autoscaler"}


def violations(package, dependencies):
    invalid = set()
    for dep in dependencies - {package}:
        if package in LIBRARIES | SERVICES and dep == "clickhouse":
            invalid.add(dep)
        if package == "boxlite" and dep.startswith("cp-"):
            invalid.add(dep)
        if package != "cp-runner" and dep == "boxlite" and package.startswith("cp-"):
            invalid.add(dep)
        if package in LIBRARIES and dep.startswith("cp-") and dep not in LIBRARIES:
            invalid.add(dep)
        if package == "cp-contracts" and (dep.startswith(("cp-", "sqlx", "deadpool-"))
                                          or dep in NETWORK):
            invalid.add(dep)
        if package == "cp-common" and dep in {"cp-contracts", "tarpc"}:
            invalid.add(dep)
        if package == "cp-runner" and (dep == "cp-database" or dep.startswith("sqlx")):
            invalid.add(dep)
        if package == "cp-autoscaler" and dep in {"cp-pubsub", "cp-storage"}:
            invalid.add(dep)
        if package in SERVICES and dep in SERVICES:
            invalid.add(dep)
    return invalid


def check_trace_fields():
    # Match the Runtime shim's no_config_json_in_tracing_sigil_workspace_wide
    # guard on Cloud-only changes without rebuilding the native test matrix.
    tracked = subprocess.check_output([
        "git", "ls-files", "-coz", "--exclude-standard", "--", "src/apps/**/*.rs",
    ])
    sources = [Path(name) for name in tracked.decode().split("\0") if name and Path(name).is_file()]
    if not sources:
        sys.exit("No Cloud Rust source files found")
    for path in sources:
        production = path.read_text().split("#[cfg(test)]", 1)[0]
        if any(token in production for token in ("%config_json", "?config_json")):
            sys.exit(f"Unredacted config_json trace in {path}")


def main():
    check_trace_fields()
    workspace = json.loads(subprocess.check_output([
        "cargo", "metadata", "--manifest-path", MANIFEST,
        "--locked", "--no-deps", "--format-version=1",
    ]))
    if Path(workspace["workspace_root"]) != Path(MANIFEST).resolve().parent:
        sys.exit("Cloud packages must resolve to the src/apps workspace")
    members = {pkg["name"] for pkg in workspace["packages"]}
    missing = (LIBRARIES | SERVICES | {"cp-bench", "cp-integration-tests"}) - members
    if missing:
        sys.exit(f"Missing workspace members: {sorted(missing)}")

    for package in sorted(LIBRARIES | SERVICES | {"boxlite"}):
        # Ignore test-only simulated peers. Check both normal and build edges.
        manifest = "Cargo.toml" if package == "boxlite" else MANIFEST
        tree = subprocess.check_output([
            "cargo", "tree", "--manifest-path", manifest, "--locked", "-p", package, "--prefix", "none",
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
            subprocess.run(["cargo", "build", "--manifest-path", MANIFEST, "--locked",
                            "-p", package, "--lib"], check=True)
            subprocess.run(["make", "cp-test", f"CRATE={package}", "CP_TEST_ARGS="], check=True)


if __name__ == "__main__":
    main()
