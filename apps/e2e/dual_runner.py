"""Disposable Linux CI only. No deployed API, credentials or shared Runner pool."""

import json
import os
import secrets
import subprocess
import time
from contextlib import ExitStack, asynccontextmanager, contextmanager
from pathlib import Path
from xml.etree import ElementTree

import local

A = "boxlite-e2e"
B = "boxlite-e2e-b"
REPORT = local.STATE / "agent-lifecycle.xml"


def sudo(*args):
    subprocess.run(["sudo", "-n", *args], check=True)


class Runner:
    def __init__(self, name, port, key):
        self.name, self.port, self.key = name, port, key
        self.unit = f"{local.PROJECT}-{port}"
        self.home = Path("/tmp") / f"bl-{local.INSTANCE_ID}-{port}"
        self.install = self.home / "boxlite"
        sudo("install", "-d", "-m", "755", self.home, self.install)

    def start(self, env, binary):
        # The old Runner checks /opt itself. Keep mount-s3 available inside the private mount.
        values = {k: env[k] for k in (
            "BOXLITE_API_URL", "API_LOG_REQUESTS", "ENVIRONMENT", "AWS_REGION",
            "AWS_ENDPOINT_URL", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_DEFAULT_BUCKET",
            "REGISTRY_PROXY_HOST", "REGISTRY_PROXY_USERNAME", "REGISTRY_PROXY_PASSWORD",
        )}
        values.update(API_PORT=str(self.port), BOXLITE_RUNNER_TOKEN=self.key,
                      BOXLITE_HOME_DIR=str(self.home / "r"), BOXLITE_RUNTIME_DIR=str(self.home / "runtime"))
        for key in ("API_VERSION", "RUNNER_DOMAIN", "INSECURE_REGISTRIES", "VOLUME_STORAGE_BACKEND",
                    "CHECKPOINTS_ENABLED", "CHECKPOINT_ARCHIVE_PREFIX", "STORAGE_EMULATOR_HOST"):
            values[key] = env[key]
        settings = local.STATE / f"{self.port}.env"
        with open(settings, "w", opener=lambda p, flags: os.open(p, flags, 0o600)) as stream:
            for key, value in values.items():
                print(f"{key}={json.dumps(value)}", file=stream)
        log = env["BOXLITE_E2E_RUNNER_LOG"]
        Path(log).touch()
        sudo("systemd-run", "--collect", "--service-type=exec", "--unit", self.unit,
             "-p", "TemporaryFileSystem=/opt:mode=0755", "-p", "BindReadOnlyPaths=-/opt/aws",
             "-p", f"WorkingDirectory={self.home}", "-p", f"BindPaths={self.install}:/opt/boxlite", "-p", f"EnvironmentFile={settings}",
             "-p", f"StandardOutput=append:{log}", "-p", "StandardError=inherit",
             "-p", "KillMode=mixed", "-p", "TimeoutStopSec=60", binary)
        local.wait_http(f"http://127.0.0.1:{self.port}/", 90)
        for _ in range(90):
            for row in local.request("/admin/runners", env):
                if row["name"] == self.name and row["state"] == "ready":
                    self.id = row["id"]
                    return
            time.sleep(1)
        raise local.Failure(f"{self.name} never became ready")

    def stop(self):
        sudo("systemctl", "stop", self.unit)

    def stop_if_active(self):
        active = subprocess.run(["systemctl", "is-active", "--quiet", self.unit], check=False)
        if active.returncode == 0:
            self.stop()

    @contextmanager
    def without_bundles(self):
        bundles = self.install / "agents/.bundles"
        saved = self.home / "saved-bundles"
        sudo("mv", "-T", bundles, saved)
        try:
            sudo("test", "!", "-e", bundles)
            yield
        finally:
            sudo("mv", "-T", saved, bundles)

    def provision(self, release):
        sudo("cp", "-r", release, self.install / "agents")


class Placement:
    def __init__(self, a, b, env):
        self.a, self.b, self.env = a, b, env

    def select(self, source, *, drain=False):
        if source not in (self.a.id, self.b.id) or (drain and source != self.a.id):
            raise local.Failure(f"Unexpected source Runner {source}")
        # Only the private compose database can be addressed by this command.
        name = A if source == self.a.id else B
        sql = (f"UPDATE runner SET unschedulable=(name='{name}'), "
               f"draining=(name='{name}' AND {str(drain).lower()}) "
               f"WHERE name IN ('{A}','{B}') RETURNING name")
        rows = local.compose(["exec", "-T", "postgres", "psql", "-U", "boxlite",
                              "-d", "boxlite_e2e", "-qAt", "-c", sql], self.env, capture=True)
        if sorted(rows.splitlines()) != [A, B]:
            raise local.Failure("Expected exactly two local Runners")


EXPECTED = {
    "test_checkpoint_archive_survives_source_deletion_and_creates_boxes",
    "test_cross_runner_checkpoint_with_managed_agents",
    "test_legacy_agent_checkpoint_restore_and_restart[legacy_agent]",
    "test_legacy_agent_checkpoint_restore_and_restart[no_agent]",
    "test_legacy_agent_box_restart_and_two_transfers",
    "test_legacy_archive_boot[reuse]",
    "test_legacy_archive_boot[missing_bundle]",
    "test_legacy_archive_boot[codex_sdk]",
    "test_agent_box_migration[legacy]",
    "test_agent_box_migration[direct]",
    "test_agent_box_migration[volume]",
}


def verify_report(path):
    cases = ElementTree.parse(path).findall(".//testcase")
    passed = {case.get("name") for case in cases
              if all(case.find(tag) is None for tag in ("skipped", "failure", "error"))}
    if missing := EXPECTED - passed:
        raise local.Failure(f"Missing or unsuccessful checkpoint cases: {sorted(missing)}")


async def exercise(env, a, b):
    from e2e_auth import auth_context, request_json
    from test_checkpoints import capture, placement, remove_box, shell, wait_stopped

    import boxlite

    ctx = auth_context()
    rt = boxlite.Boxlite.rest(boxlite.BoxliteRestOptions(
        url=ctx.url, credential=boxlite.ApiKeyCredential(ctx.token), path_prefix=ctx.path_prefix))

    async def seed(kind, marker):
        name = f"e2e-agents-{kind}"
        if kind == "volume":
            status, volume = request_json("POST", ctx.v1("volumes"), {"name": name})
            assert status in (200, 201), status
            status, _ = request_json("POST", ctx.v1("boxes"), {
                "name": name, "image": local.GUEST_IMAGE,
                "mounts": [{"type": "volume", "source": volume["id"], "target": "/data", "read_only": False}],
            }, timeout=90)
            assert status in (200, 201), status
            box = await rt.get(name)
        else:
            box = await rt.create(boxlite.BoxOptions(image=local.GUEST_IMAGE, cpus=1, memory_mib=1024), name=name)
        assert (await placement(box))[0] == a.id
        await shell(box, f"mkdir -p /workspace && echo {marker} > /workspace/probe && sync")
        return box

    plain = await seed("plain", "no-agent-checkpoint")
    os.environ["BOXLITE_E2E_NO_AGENT_CHECKPOINT"] = (await capture(rt, plain, "plain")).id
    await remove_box(rt, plain.id)
    a.provision(local.STATE / "old")
    original = await seed("bundle", "legacy-agent-checkpoint")
    os.environ["BOXLITE_E2E_LEGACY_AGENT_CHECKPOINT"] = (await capture(rt, original, "bundle")).id
    os.environ["BOXLITE_E2E_LEGACY_AGENT_BOX"] = original.id
    legacy = await seed("legacy", "e2e-migrate-legacy")
    await legacy.stop()
    await wait_stopped(rt, legacy.id)
    os.environ["BOXLITE_E2E_MIGRATE_LEGACY_BOX"] = legacy.id

    a.stop()
    agents = a.install / "agents"
    sudo("mv", agents, a.home / "previous")
    for runner in (a, b):
        runner.provision(local.STATE / "current")
    sudo("mv", a.home / "previous/.bundles", agents)
    binary = local.STATE / "bin/runner"
    a.start(env, binary)
    for box in (original, legacy):
        await (await rt.get(box.id)).start()
    for kind in ("direct", "volume"):
        box = await seed(kind, f"e2e-migrate-{kind}")
        os.environ[f"BOXLITE_E2E_MIGRATE_{kind.upper()}_BOX"] = box.id

    status, _ = request_json("POST", "/admin/runners", {
        "regionId": "us", "name": B, "apiKey": b.key, "apiVersion": "2", "domain": "127.0.0.1",
        "apiUrl": f"http://127.0.0.1:{b.port}", "proxyUrl": local.endpoint("PROXY"),
    })
    assert status == 201, status
    b.start(env, binary)


@asynccontextmanager
async def stack():
    if os.getenv("RUNNER_ENVIRONMENT") != "github-hosted" or os.getenv("GITHUB_ACTIONS") != "true":
        raise local.Failure("Requires a disposable GitHub-hosted VM")
    with local.stack_lock():
        local.write_files()
        env = local.base_env()
        os.environ.pop("BOXLITE_E2E_SKIP_PATH_VERIFY", None)
        os.environ.update(env)
        a = Runner(A, local.PORTS["RUNNER"], env["BOXLITE_RUNNER_TOKEN"])
        b = Runner(B, a.port + 1, secrets.token_hex(32))
        try:
            for runner in (a, b):
                sudo("cp", "-rL", env["BOXLITE_RUNTIME_DIR"], runner.home / "runtime")
            # Compose runs the PostgreSQL and Redis probes inside their containers.
            local.compose(["up", "-d", "--wait", "--wait-timeout", "120"], env)
            local.wait_http_dependencies()
            local.create_bucket(env)
            local.start(env, start_runner=lambda: a.start(env, local.STATE / "bin/boxlite-runner"))
            local.fixture(env)
            await exercise(env, a, b)
            pair = Placement(a, b, env)
            pair.select(a.id)
            yield pair
        finally:
            with ExitStack() as cleanup:
                cleanup.callback(local.compose, ["down", "-v"], env)
                cleanup.callback(local.stop_host)
                for runner in (a, b):
                    cleanup.callback(runner.stop_if_active)
