"""Isolated kind, temporary PostgreSQL and a loopback Compute Engine endpoint."""
import contextlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

FIXTURES = Path(__file__).resolve().parent / "fixtures"


class GCE(BaseHTTPRequestHandler):
    posts = []

    def do_POST(self):
        path = urllib.parse.urlsplit(self.path)
        if not path.path.endswith("/regions/us-east5/instances/bulkInsert"):
            return self.send_error(404)
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.posts.append((urllib.parse.parse_qs(path.query)["requestId"][0], body))
        # Persist and drop the response. Returning a failure response would
        # not exercise a lost receipt.
        self.close_connection = True

    def do_GET(self):
        uri = urllib.parse.urlsplit(self.path)
        path = uri.path
        if path.endswith("release-candidate.json"):
            raw = (FIXTURES / "release-candidate.json").read_bytes()
        elif path.endswith("instanceTemplates/next-dev-v1"):
            raw = (FIXTURES / "template.json").read_bytes().replace(b"cp-dev-runner@", b"cp-local-ha-runner@")
        elif "/images/" in path:
            image = "1234" if path.endswith("runner-v1") else "1235"
            raw = json.dumps(dict(id=image, status="READY", diskSizeGb="20")).encode()
        elif self.posts and "/aggregated/" in path:
            request, body = self.posts[0]
            zone = "zones/us-east5-a"
            base = f"projects/example-next/{zone}"
            if path.endswith("instances"):
                def vm(index):
                    name = f"next-ha-{index:04}"
                    return dict(name=name, id=str(index), zone=zone, status="RUNNING",
                                selfLink=f"{base}/instances/{name}", machineType="n4-standard-32",
                                labels=body["instanceProperties"]["labels"], labelFingerprint="etag",
                                disks=[dict(deviceName=n, autoDelete=n == "boot", source=f"{base}/disks/{name}-{n}")
                                       for n in ("boot", "data")])
                page = dict(instances=[vm(i) for i in range(1, 13)])
            elif request in uri.query:
                op = dict(clientOperationId=request, operationType="bulkInsert", operationGroupId="101",
                          region="regions/us-east5", name="op-1")
                page = dict(operations=[op])
            else:
                page = dict(operations=[
                    dict(operationType="insert", status="DONE", operationGroupId="101",
                         targetLink=f"{base}/instances/next-ha-{i:04}",
                         error=dict(errors=[dict(code="ZONE_RESOURCE_POOL_EXHAUSTED")]))
                    for i in range(13, 21)])
            raw = json.dumps({"items": {zone: page}}).encode()
        else:
            return self.send_error(404)
        self.send_response(200)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def run(*args, **kwargs):
    return subprocess.run(args, check=True, text=True, **kwargs)


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def ready(check):
    for _ in range(150):
        if check():
            return
        time.sleep(0.2)
    raise TimeoutError("local service did not become ready")


def verify_migrations(container, evidence):
    """Exercise the release job against the pre-ledger schema and a fresh DB."""
    sys.path.insert(0, str(FIXTURES.parents[2] / "deploy"))
    from jobs import migrate
    from release.candidate import snapshots

    def psql(db, sql):
        return run("docker", "exec", "-i", container, "psql", "-X", "-qAt",
                   "-v", "ON_ERROR_STOP=1", "-U", "cp", "-d", db, input=sql,
                   stdout=subprocess.PIPE).stdout.strip()

    hashes = snapshots()[1]
    script = migrate.script({"migrations": hashes}, "dev", "us-east5")
    receipts = {}
    for db in ("clean_install", "upgrade"):
        psql("postgres", f"CREATE DATABASE {db}")
        if db == "upgrade":
            psql(db, (migrate.MIGRATIONS / "0001_control_plane.sql").read_text())
            psql(db, "INSERT INTO scaling_plan VALUES ('legacy','req','us-east5',2,'pending',1)")
        first = psql(db, script)
        psql(db, "UPDATE pool_control SET revision=3,stable_candidate_tag='v1',"
                 "stable_manifest_sha256=repeat('a',64)")
        second = psql(db, script)
        if (first != second or dict(line.split("|", 1) for line in first.splitlines()) != hashes
                or psql(db, "SELECT revision,stable_candidate_tag FROM pool_control") != "3|v1"):
            raise AssertionError("migration replay changed the pool or its ledger")
        if db == "upgrade" and psql(db, "SELECT status FROM scaling_plan WHERE plan_id='legacy'") != "pending":
            raise AssertionError("migration damaged an unscoped plan")
        receipts[db] = hashes
    verify_delivery_intent(psql)
    (evidence / "migrations.json").write_text(json.dumps(receipts, indent=2))


def verify_delivery_intent(psql):
    sys.path.insert(0, str(FIXTURES.parents[2]))
    from release.delivery import EMPTY, INTENT

    # Use a separate database to leave the migration and handoff fixtures intact.
    psql("postgres", "CREATE DATABASE dispatch_test")
    def sql(text):
        return psql("dispatch_test", text)

    for path in sorted((FIXTURES.parents[2] / "migrations").glob("*.sql")):
        sql(path.read_text())
    sql("""SELECT cp_init_next_pool('ultra','us-east5');
        UPDATE pool_control SET writer_term='term', stable_candidate_tag='mock-v1',
            stable_manifest_sha256=repeat('a',64);
        INSERT INTO scaling_plan (plan_id,request_id,region_id,target_count,status,revision,env,pool_id,
            action,config_version,expires_at,summary,request_spec)
        SELECT 'plan','request',region_id,1,'submitting',1,env,pool_id,'create',1,now()+interval '5 min',
            '{"executor":"mac"}',jsonb_build_object('tag',stable_candidate_tag,
            'manifest_sha256',stable_manifest_sha256,'config_version',1) FROM pool_control;""")
    query = "\\set plan plan\n\\set request request\n" + INTENT
    if json.loads(sql(query))["fresh"] is not True:
        raise AssertionError("fresh decision not authorized")
    for change in ("UPDATE scaling_plan SET expires_at=now()", "UPDATE scaling_plan SET operation_id='op'"):
        sql(change)
        if json.loads(sql(query))["fresh"] is not False:
            raise AssertionError("unsafe resubmission")
        sql("UPDATE scaling_plan SET expires_at=now()+interval '5 min',operation_id=NULL")
    for change in ("UPDATE pool_control SET writer_term=NULL",
                   "UPDATE pool_control SET stable_candidate_tag='mock-other'",
                   "UPDATE scaling_plan SET target_count=2",
                   "UPDATE scaling_plan SET summary='{}'",
                   "UPDATE pool_control SET pause_state='paused',release_id='x',pause_request_id='y',"
                   "paused_at=now(),renew_until=now()+interval '1 min'"):
        # Temporary faults must not survive the transaction.
        if sql("BEGIN; " + change + ";\n" + query.replace("BEGIN READ ONLY;", "").replace("COMMIT;", "ROLLBACK;")):
            raise AssertionError("unsafe or foreign decision was accepted")
    empty = query.replace(INTENT, EMPTY)
    if sql(empty) != "f":
        raise AssertionError("unconfirmed host can never be retired")
    sql("UPDATE scaling_plan SET status='delivered'")
    terminal = json.loads(sql(query))
    if terminal["fresh"] is not False or terminal["phase"] != "delivered":
        raise AssertionError("terminal decision must allow only readback")
    if sql(empty) != "t":
        raise AssertionError("cannot verify empty disposable pool")
    sql("""UPDATE scaling_plan SET status='failed',summary=summary ||
        '{"failed":1,"delivered":0,"unknown":0,"operation_id":"op","operation_group_id":"g"}'::jsonb""")
    failed = json.loads(sql(query))
    if failed["fresh"] is not False or failed["failure"] != dict(operation_id="op", operation_group_id="g"):
        raise AssertionError("failure must identify the exact operation")
    print("Mac delivery SQL guards verified")


def check():
    missing = [cmd for cmd in ("docker", "kind", "kubectl") if not shutil.which(cmd)]
    if missing:
        raise SystemExit(f"missing required tools: {', '.join(missing)}")
    if os.getenv("DOCKER_HOST", "unix://").split(":")[0] != "unix":
        raise SystemExit("requires a local Docker socket")
    host = run("docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}",
               capture_output=True).stdout.strip()
    if not host.startswith("unix://"):
        raise SystemExit("refusing a remote Docker context")
    run("docker", "info", stdout=subprocess.DEVNULL)
    name = "scaler-ha-" + secrets.token_hex(6)
    evidence = Path("target/cp-local") / name
    evidence.mkdir(parents=True)
    with contextlib.ExitStack() as cleanup:
        tmp = cleanup.enter_context(tempfile.TemporaryDirectory())
        kube = str(Path(tmp) / "kubeconfig")
        cleanup.callback(run, "kind", "delete", "cluster", "--name", name, "--kubeconfig", kube)
        run("kind", "create", "cluster", "--name", name, "--kubeconfig", kube, "--wait", "90s")
        kube_cmd = ["kubectl", "--kubeconfig", kube, "--context", f"kind-{name}"]
        for namespace in ("cp-local-ha", "cp-local-process"):
            run(*kube_cmd, "create", "namespace", namespace)
            lease = {"kind": "Lease", "apiVersion": "coordination.k8s.io/v1",
                     "metadata": {"name": "autoscaler-next", "namespace": namespace}, "spec": {}}
            run(*kube_cmd, "create", "-f", "-", input=json.dumps(lease))
        proxy_port = port()
        proxy = subprocess.Popen([*kube_cmd, "proxy", "--address", "127.0.0.1",
                                  "--port", str(proxy_port)])
        cleanup.callback(proxy.wait, timeout=10)
        cleanup.callback(proxy.terminate)
        def listening():
            with socket.socket() as s:
                return s.connect_ex(("127.0.0.1", proxy_port)) == 0
        ready(listening)
        password = secrets.token_hex(24)
        run("docker", "run", "--rm", "--name", name, "-d", "-p", "127.0.0.1::5432",
            "-e", "POSTGRES_USER=cp", "-e", "POSTGRES_DB=scaler_ha",
            "-e", "POSTGRES_PASSWORD", "postgres:16",
            env=dict(os.environ, POSTGRES_PASSWORD=password))
        cleanup.callback(run, "docker", "stop", name)
        pg_port = run("docker", "port", name, "5432", capture_output=True).stdout.strip().split(":")[-1]
        ready(lambda: subprocess.run(["docker", "exec", name, "pg_isready", "-h", "127.0.0.1",
                                      "-U", "cp", "-d", "scaler_ha"], capture_output=True).returncode == 0)
        verify_migrations(name, evidence)
        gce = cleanup.enter_context(HTTPServer(("127.0.0.1", 0), GCE))
        worker = threading.Thread(target=gce.serve_forever)
        worker.start()
        cleanup.callback(worker.join)
        cleanup.callback(gce.shutdown)
        env = dict(os.environ,
                   CP_HA_DATABASE=f"postgres://cp:{password}@127.0.0.1:{pg_port}/scaler_ha",
                   CP_HA_PROXY=f"http://127.0.0.1:{proxy_port}",
                   CP_HA_GCE=f"http://127.0.0.1:{gce.server_port}",
                   CP_HA_ADMIN=f"127.0.0.1:{port()}",
                   CP_SCALER_READ_TOKEN=secrets.token_hex(32),
                   CP_SCALER_OPS_TOKEN=secrets.token_hex(32),
                   CP_SCALER_RELEASE_TOKEN=secrets.token_hex(32))
        env.pop("CP_HA_REPLICA", None)
        result = subprocess.run(["make", "cp-test", "CRATE=cp-autoscaler",
                                 "CP_TEST_ARGS=--test ha -- --ignored --nocapture"],
                                env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        log = result.stdout.replace(password, "[redacted]")
        print(log)
        (evidence / "ha.log").write_text(log)
        (evidence / "submissions.json").write_text(json.dumps(GCE.posts, indent=2))
        result.check_returncode()
        counter = "plan_store::tests::rolling_reclamation_window"
        counts = run("make", "cp-test", "CRATE=cp-autoscaler",
                     f"CP_TEST_ARGS=--lib -- --ignored --exact {counter}",
                     env=env, capture_output=True).stdout
        if f"test {counter} ... ok" not in counts:
            raise AssertionError("rolling window database test did not run")
        print(counts)
        if len(GCE.posts) != 1 or GCE.posts[0][1]["count"] != "20":
            raise AssertionError("expected exactly one bulk submission for 20 hosts")
        print(f"one submission for {GCE.posts[0][0]}, evidence {evidence}")


if __name__ == "__main__":
    check()
