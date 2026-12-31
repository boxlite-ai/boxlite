"""Manage one isolated local project and archive diagnostics even on failure."""

import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
import time
from urllib.request import ProxyHandler, build_opener

from stack import GROUPS, HERE, compose_spec

ROOT = HERE.parents[2]
RUN = Path(os.environ.get("CP_RUN_DIR", ROOT / "target/cp-local")).resolve()
STATE = RUN / "active.json"
GROUP = os.environ.get("CP_GROUP", "all")
COMPOSE = ["docker-compose"] if shutil.which("docker-compose") else ["docker", "compose"]
LOOPBACK = "127.0.0.1"


def execute(args, *, env=None, stdin=None, timeout=120):
    result = subprocess.run(args, env=env, input=stdin, capture_output=True,
                            timeout=timeout, text=True, cwd=ROOT)
    if result.returncode:
        raise RuntimeError(f"{args[:3]} failed: {result.stderr[-2000:]} {result.stdout[-500:]}")
    return result.stdout.strip()


def await_ready(name, probe):
    end = time.monotonic() + 90
    error = None
    while time.monotonic() < end:
        try:
            if probe():
                return
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
            error = exc
        time.sleep(0.5)
    raise RuntimeError(f"{name} readiness timeout. Last error: {error}")


def check_proxy(port):
    with socket.create_connection((LOOPBACK, port), timeout=2) as conn:
        conn.sendall(b"*2\r\n$3\r\nGET\r\n$7\r\ncp-test\r\n")
        return conn.makefile("rb").readline() == b"$-1\r\n"


def check_http(url):
    opener = build_opener(ProxyHandler({}))
    with opener.open(url, timeout=3) as response:
        return response.status == 200


def local_daemon():
    endpoint = os.getenv("DOCKER_HOST") or execute(
        ["docker", "context", "inspect", "-f", "{{.Endpoints.docker.Host}}"], timeout=10)
    if not endpoint.startswith("unix://"):
        raise RuntimeError("Select a local Docker context on a Unix socket")
    return endpoint


def read_endpoints(path):
    values = json.loads(path.read_text())
    forms = {
        "CP_OTLP_CLICKHOUSE_URL": r"http://127[.]0[.]0[.]1:[0-9]+",
        "CP_CLICKHOUSE_URL": r"http://127[.]0[.]0[.]1:[0-9]+",
        "CP_CLICKHOUSE_USER": "cp_test",
        "CP_CLICKHOUSE_PASSWORD": "[0-9a-f]{32}",
        "CP_DATABASE_URL": r"postgres://cp:[a-f0-9]{32}@127[.]0[.]0[.]1:[0-9]+/cp",
        "CP_VALKEY_URL": r"redis://127[.]0[.]0[.]1:[0-9]+",
        "CP_SECONDARY_VALKEY_URL": r"redis://127[.]0[.]0[.]1:[0-9]+",
        "CP_REDIS_URL": r"redis://127[.]0[.]0[.]1:[0-9]+",
        "CP_OTLP_URL": r"http://127[.]0[.]0[.]1:[0-9]+",
        "CP_OTLP_SINK_PORT": r"[0-9]+",
    }
    for key, value in values.items():
        if key not in forms or not re.fullmatch(forms[key], value):
            raise RuntimeError("Unsafe local endpoint settings")
    return values


class Project:
    def __init__(self, name, group, socket_path=None):
        if not re.fullmatch(r"boxlite-cp-[0-9a-f]{16}", name) or group not in GROUPS:
            raise RuntimeError("Invalid local project state")
        self.socket_path = local_daemon()
        if socket_path and self.socket_path != socket_path:
            raise RuntimeError("Switch back to the Docker context that owns this project")
        self.name = name
        self.group = group
        self.path = RUN / name
        self.spec = self.path / "compose.json"
        self.settings = self.path / "endpoints.json"

    def compose(self, *args, **kwargs):
        return execute([*COMPOSE, "--project-name", self.name, "-f", str(self.spec), *args], **kwargs)

    def port(self, name, internal):
        address = self.compose("port", name, str(internal))
        host, port = address.rsplit(":", 1)
        if host != LOOPBACK:
            raise RuntimeError(f"Unsafe port mapping: {address}")
        return int(port)

    def cluster(self, backend):
        nodes = [f"{backend}-{i}" for i in range(4 if self.group == "capacity" else 3)]
        cli = f"{backend}-cli"

        def run(node, *args):
            return self.compose("exec", "-T", node, cli, *args, timeout=45)

        addresses = []
        for node in nodes:
            await_ready(node, lambda: run(node, "PING") == "PONG")
            container = self.compose("ps", "-q", node)
            addresses.append(execute(["docker", "inspect", "-f",
                                       "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
                                       container]))
        if self.group == "capacity":
            # The CLI's create helper requires three primaries. Explicitly assign both
            # slot ranges before attaching replicas. This profile tests load, not quorum.
            for address in addresses[1:]:
                run(nodes[0], "cluster", "meet", address, "6379")
            for node in nodes:
                await_ready(node, lambda: "cluster_known_nodes:4" in run(node, "cluster", "info"))
            for i, primary in enumerate(nodes[:2]):
                run(primary, "cluster", "addslotsrange", str(8192 * i), str(8192 * (i + 1) - 1))
                run(nodes[i + 2], "cluster", "replicate", run(primary, "cluster", "myid"))
            for node in nodes[2:]:
                await_ready(node, lambda: "master_link_status:up" in run(node, "info", "replication"))
            for node in nodes[:2]:
                await_ready(node, lambda: "connected_slaves:1" in run(node, "info", "replication"))
            output = run(nodes[0], "cluster", "nodes")
        else:
            output = run(nodes[0], "--cluster", "create", *(ip + ":6379" for ip in addresses),
                         "--cluster-replicas", "0", "--cluster-yes")
        (self.path / f"{backend}.log").write_text(output)
        for node in nodes:
            await_ready(node, lambda: "cluster_state:ok" in run(node, "cluster", "info"))
        return addresses[0]

    def start(self):
        self.path.mkdir()
        arch = execute(["docker", "info", "-f", "{{.Architecture}}"], timeout=10)
        if arch not in {"aarch64", "arm64", "x86_64", "amd64"}:
            raise RuntimeError(f"Unsupported Docker architecture: {arch}")
        print(f"Docker architecture {arch}", flush=True)
        execute([*COMPOSE, "version"], timeout=10)
        password = secrets.token_hex(16)
        seeds = {}
        # A Docker-assigned ephemeral port can change when Envoy restarts.
        # Reserve distinct loopback ports, then publish explicit mappings for this run.
        with contextlib.ExitStack() as stack:
            def free_port():
                sock = stack.enter_context(socket.socket())
                sock.bind((LOOPBACK, 0))
                return sock.getsockname()[1]

            sink = free_port()
            spec = compose_spec(self.group, password, sink, seeds)
            for service in spec["services"].values():
                if "ports" in service:
                    internal = service["ports"][0].rsplit(":", 1)[1]
                    service["ports"] = [f"{LOOPBACK}:{free_port()}:{internal}"]
        self.spec.write_text(json.dumps(spec, indent=2))
        self.compose("config", "--quiet")
        STATE.write_text(json.dumps({"name": self.name, "group": self.group, "socket_path": self.socket_path}))
        services = [name for name in spec["services"] if not name.endswith("-proxy")]
        self.compose("up", "-d", *services, timeout=420)
        endpoints = {}
        components = GROUPS[self.group]
        for backend in sorted(components & {"valkey", "redis"}):
            seeds[backend] = self.cluster(backend)
        if seeds:
            resolved = compose_spec(self.group, password, sink, seeds)
            proxies = [name for name in spec["services"] if name.endswith("-proxy")]
            for name in proxies:
                spec["services"][name]["command"] = resolved["services"][name]["command"]
            self.spec.write_text(json.dumps(spec, indent=2))
            self.compose("up", "-d", *proxies, timeout=240)
        if self.group == "capacity":
            port = self.port("second-proxy", 6379)
            await_ready("second-proxy", lambda: check_proxy(port))
            endpoints["CP_SECONDARY_VALKEY_URL"] = f"redis://{LOOPBACK}:{port}"
        for backend in seeds:
            port = self.port(f"{backend}-proxy", 6379)
            await_ready(f"{backend}-proxy", lambda: check_proxy(port))
            endpoints[f"CP_{backend.upper()}_URL"] = f"redis://{LOOPBACK}:{port}"
        if "db" in components:
            port = self.port("db", 5432)
            await_ready("db", lambda: "accepting connections" in self.compose(
                "exec", "-T", "db", "pg_isready", "-h", LOOPBACK, "-U", "cp", "-d", "cp"))
            migration = "\n".join(p.read_text() for p in sorted((HERE.parent / "migrations").glob("*.sql")))
            self.compose("exec", "-T", "db", "psql", "-X", "-v", "ON_ERROR_STOP=1",
                         "-1", "-U", "cp", "-d", "cp", stdin=migration)
            endpoints["CP_DATABASE_URL"] = f"postgres://cp:{password}@{LOOPBACK}:{port}/cp"
        if "clickhouse" in components:
            url = f"http://{LOOPBACK}:{self.port('clickhouse', 8123)}"
            await_ready("clickhouse", lambda: check_http(f"{url}/ping"))
            collector = self.port("otel-db", 4318)
            await_ready("otel-db", lambda: socket.create_connection((LOOPBACK, collector), 2).close() is None)
            endpoints["CP_OTLP_CLICKHOUSE_URL"] = f"http://{LOOPBACK}:{collector}"
            endpoints.update(CP_CLICKHOUSE_URL=url, CP_CLICKHOUSE_USER="cp_test",
                             CP_CLICKHOUSE_PASSWORD=password)
        if "collector" in components:
            port = self.port("collector", 4318)
            await_ready("collector", lambda: socket.create_connection((LOOPBACK, port), 2).close() is None)
            endpoints["CP_OTLP_URL"] = f"http://{LOOPBACK}:{port}"
            endpoints["CP_OTLP_SINK_PORT"] = str(sink)
        self.settings.write_text(json.dumps(endpoints, indent=2))
        print(f"Ready. Endpoints in {self.settings}", flush=True)

    def stop(self):
        if not STATE.exists():
            return
        with contextlib.suppress(RuntimeError, subprocess.TimeoutExpired):
            (self.path / "containers.log").write_text(self.compose("logs", "--no-color"))
        self.compose("down", "--volumes", "--timeout", "5")
        STATE.unlink()
        self.settings.unlink(missing_ok=True)
        self.spec.unlink(missing_ok=True)
        print(f"Removed {self.name}. Evidence in {self.path}", flush=True)

    def integration(self, *, check=False):
        groups = GROUPS[GROUP]
        if not groups.issubset(GROUPS[self.group]):
            raise RuntimeError("Active project lacks dependencies for this group")
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("GOOGLE_", "CLOUDSDK_", "GCP_", "PG", "CP_", "OTEL_"))
               and key not in {"DATABASE_URL", "REDIS_URL", "MAKEFLAGS", "MAKEOVERRIDES"}}
        endpoints = read_endpoints(self.settings)
        required = {"db": "CP_DATABASE_URL", "valkey": "CP_VALKEY_URL", "redis": "CP_REDIS_URL",
                    "collector": "CP_OTLP_URL",
                    "clickhouse": "CP_CLICKHOUSE_URL"}
        if any(required[c] not in endpoints for c in groups):
            raise RuntimeError("Incomplete local endpoint settings")
        env.update(endpoints)
        env.update(NO_PROXY="localhost,127.0.0.1,::1", no_proxy="localhost,127.0.0.1,::1",
                   GOOGLE_APPLICATION_CREDENTIALS=os.devnull)
        log_path = self.path / "tests.log"

        def run(*args, variables=None, need_test=False):
            cmd = ["make", *args]
            print(" ".join(cmd), flush=True)
            with log_path.open("a+") as output:
                output.write(f"\n{' '.join(cmd)}\n")
                output.flush()
                start = output.tell()
                result = subprocess.run(cmd, cwd=ROOT, env={**env, **(variables or {})},
                                        stdout=output, stderr=subprocess.STDOUT, timeout=900)
                output.seek(start)
                logs = output.read()
            if result.returncode or (need_test and not re.search(r"test result: ok\. [1-9]\d* passed", logs)):
                raise RuntimeError(f"{cmd} failed or ran no tests, see {log_path}\n{logs[-3000:]}")
            print(logs[-500:], flush=True)

        def integration_test(package, name, variables=None):
            run("cp-test", f"CRATE=cp-{package}", f"CP_TEST_ARGS=--test {name} -- --ignored",
                variables=variables, need_test=True)

        if check:
            run("cp-test", need_test=True)
        if GROUP == "capacity":
            if self.group != GROUP:
                raise RuntimeError("The capacity check requires its dedicated two-shard profile")
            run("cp-test", "CRATE=cp-integration-tests",
                "CP_TEST_ARGS=--test capacity_wave -- --ignored --nocapture", need_test=True)
            return
        if GROUP == "clickhouse":
            integration_test("integration-tests", "clickhouse")
            integration_test("integration-tests", "collector")
        if "db" in groups:
            integration_test("database", "postgres")
        if GROUP in ("all", "autoscaler"):
            run("cp-test", "CRATE=cp-autoscaler",
                "CP_TEST_ARGS=--lib certificate::tests::bootstrap -- --ignored", need_test=True)
            run("cp-test", "CRATE=cp-autoscaler",
                "CP_TEST_ARGS=--lib reconcile::retire::tests -- --ignored", need_test=True)
        for backend in sorted(groups & {"redis", "valkey"}):
            print(f"Envoy → {backend}", flush=True)
            with self.restart_proxy(backend) as sync:
                integration_test("valkey", "cluster", {
                    "CP_VALKEY_URL": env[f"CP_{backend.upper()}_URL"], "CP_RESTART_DIR": str(sync),
                })
        if GROUP == "all":
            print("Business scripts through Envoy → Redis", flush=True)
            # Keep the workspace feature set so Cargo can reuse the test binaries.
            for test in ("admission", "alignment", "commerce", "sdk_runner_flow", "box_lifecycle"):
                run("cp-test", f"CP_TEST_ARGS=--test {test} -- --ignored",
                    variables={"CP_VALKEY_URL": env["CP_REDIS_URL"]}, need_test=True)
        # The API and full groups already execute this target through cp-api.
        if GROUP == "autoscaler":
            integration_test("integration-tests", "mocks")
        if GROUP in ("all", "runner"):
            integration_test("runner", "clients")
        for example in ("runner", "autoscaler", "telemetry", "api"):
            if GROUP in ("all", example):
                run(f"cp-{example}", need_test=example == "api")

    @contextlib.contextmanager
    def restart_proxy(self, backend):
        """Wait for a real committed write, then restart this project's proxy only."""
        import threading

        sync = self.path / f"restart-{backend}"
        sync.mkdir(exist_ok=True)
        sent, ready = sync / "sent", sync / "ready"
        sent.unlink(missing_ok=True)
        ready.unlink(missing_ok=True)
        done = threading.Event()
        errors = []

        def restart():
            while not done.wait(0.05):
                if not sent.exists():
                    continue
                try:
                    name = f"{backend}-proxy"
                    self.compose("restart", "-t", "1", name)
                    port = self.port(name, 6379)
                    await_ready(name, lambda: check_proxy(port))
                    ready.touch()
                except Exception as error:
                    errors.append(error)
                return

        worker = threading.Thread(target=restart)
        worker.start()
        try:
            yield sync
        finally:
            done.set()
            worker.join()
            if errors:
                raise errors[0]
        if not ready.exists():
            raise RuntimeError("Envoy restart was not verified")


def main(action):
    if GROUP not in GROUPS:
        raise RuntimeError(f"Unknown CP_GROUP. Select one of {sorted(GROUPS)}")
    if action in ("cp-local-config", "cp-local-pull"):
        spec = compose_spec(GROUP, "example", 12345, {})
        command = [*COMPOSE, "-f", "-", "--project-name", "cp-validation"]
        if action == "cp-local-pull":
            local_daemon()
            execute([*command, "pull", "--policy", "missing", "--quiet"], stdin=json.dumps(spec))
        else:
            execute([*command, "config", "--quiet"], stdin=json.dumps(spec))
            print("Validated Compose services:", ", ".join(spec["services"]))
        return
    RUN.mkdir(parents=True, exist_ok=True)
    with (RUN / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if STATE.exists():
            project = Project(**json.loads(STATE.read_text()))
            if action == "cp-local-down":
                project.stop()
            elif action == "cp-integration":
                project.integration()
            else:
                raise RuntimeError("Project already running. Use cp-integration or a fresh CP_RUN_DIR")
            return
        if action == "cp-local-down":
            return
        if action == "cp-integration":
            raise RuntimeError("No project is active. Run make cp-local-up first")
        project = Project("boxlite-cp-" + secrets.token_hex(8), GROUP)
        print(f"Evidence in {project.path}", flush=True)
        try:
            project.start()
            if action == "cp-local-check":
                project.integration(check=True)
            else:
                return
        except BaseException as error:
            if project.path.exists():
                (project.path / "failure.log").write_text(str(error))
            project.stop()
            raise
        project.stop()


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["cp-local-up", "cp-local-down", "cp-local-check",
                                          "cp-integration", "cp-local-config", "cp-local-pull"])
    try:
        main(parser.parse_args().action)
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as exc:
        sys.exit(f"Local check failed: {exc}")
