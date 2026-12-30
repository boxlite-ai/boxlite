"""Run in one disposable Linux network namespace with a freshly migrated database."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid


def prepare(path, binary, expected):
    apps = Path(__file__).resolve().parents[3]
    sys.path[:0] = [str(apps / "deploy"), str(apps)]
    from certificates.material import initialize
    from jobs import migrate
    from release import candidate

    if any((d / ".git").exists() for d in (path, *path.parents)):
        raise ValueError("use a fresh private temporary directory outside Git")
    path.mkdir(mode=0o700)
    shutil.copyfile(binary, path / "cp-api")
    if hashlib.sha256((path / "cp-api").read_bytes()).hexdigest() != expected:
        raise ValueError("unverified API binary")
    (path / "cp-api").chmod(0o700)
    with tempfile.TemporaryDirectory() as work:
        temp = Path(work).resolve()
        (temp / "pass").write_text(secrets.token_urlsafe(32))
        initialize(temp / "deploy", temp / "offline", temp / "pass")
        shutil.copytree(temp / "deploy/ultra-api-tls", path / "tls")
        shutil.copyfile(temp / "deploy/trust/https-ca.crt", path / "ca.crt")
    manifest = {"migrations": candidate.snapshots()[1]}
    (path / "db.sql").write_text(migrate.script(manifest, "ultra", "us-east5"))
    here = Path(__file__).resolve().parent
    for source in (here / "smoke.py", here / "smoke.sh", here.parent / "server.py"):
        shutil.copyfile(source, path / source.name)


def fixtures():
    token = secrets.token_urlsafe(32)
    org = str(uuid.uuid4())
    Path("test.env").write_text(json.dumps({"CP_COMMERCE_ORGANIZATION_ID": org, "CP_COMMERCE_TOKEN": token}))
    user_key = secrets.token_urlsafe(32)
    Path("key").write_text("Authorization: Bearer " + user_key + "\n")
    print(f"""
        CREATE TABLE "user" (id text PRIMARY KEY, role text);
        CREATE TABLE organization (id uuid PRIMARY KEY, suspended bool, max_cpu_per_box int,
          max_memory_per_box int, max_disk_per_box int, image_count_limit int DEFAULT 20);
        CREATE TABLE organization_user ("organizationId" uuid, "userId" text);
        CREATE TABLE api_key ("organizationId" uuid, "userId" text, "keyHash" text UNIQUE,
          permissions text[], "expiresAt" timestamp);
        INSERT INTO "user" VALUES ('test','user');
        INSERT INTO organization VALUES ('{org}',false,8,32,100);
        INSERT INTO organization_user VALUES ('{org}','test');
        INSERT INTO api_key VALUES ('{org}','test','{hashlib.sha256(user_key.encode()).hexdigest()}',
           ARRAY['write:boxes','delete:boxes'],timezone('UTC',now())+interval '1 hour');
        INSERT INTO usage_outbox(org_id,box_id,region_id,instance_id,run_epoch,start_ms,end_ms,cpu_milli,mem_mib,disk_bytes)
         VALUES ('{org}','sample000001','us-east5','test',1,100000,105000,1000,1024,10737418240);
        UPDATE commerce_task SET negative_orgs=ARRAY['{org}'] WHERE task='balances';
    """)


os.umask(0o077)
if sys.argv[1] == "prepare":
    prepare(Path(sys.argv[2]).resolve(), Path(sys.argv[3]), sys.argv[4])
    sys.exit(0)
if sys.argv[1] == "fixtures":
    fixtures()
    sys.exit(0)
interfaces = {line.split(":")[0].strip() for line in Path("/proc/net/dev").read_text().splitlines()[2:]}
if sys.argv[1] != "check" or interfaces != {"lo"}:
    raise ValueError("an isolated, networkless Linux guest is required")

settings = json.loads(Path("test.env").read_text())
env = dict(os.environ, CP_ENV="ultra", **settings)
url = "http://127.0.0.1:17880"
api = dict(env, CP_REGION="us-east5", CP_GCP_PROJECT="example-ultra", POD_UID=str(uuid.uuid4()), CP_LEDGER_EPOCH="1",
           CP_CPU_BPS="10000", CP_MEMORY_BPS="10000", CP_RUNNER_RPC_PORT="50051", CP_NATIVE_DISPATCH_PORT="50052",
           CP_VALKEY_URL="redis://127.0.0.1:6379", OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:4318",
           CP_REQUIRED_CAPABILITIES='["kvm"]', CP_COMMERCE_PUBLIC_URL=url, CP_COMMERCE_INTERNAL_URL=url,
           CP_DATABASE_URL="postgresql://postgres@127.0.0.1:5432/postgres")


def request(path, *args):
    cmd = ["curl", "-q", "-s", "--noproxy", "*", "--max-time", "18", "--resolve",
           "api.ultra.internal:8443:127.0.0.1", "--cacert", "ca.crt", "-H", "@key",
           "-w", "%{http_code}", "-o", "body", "https://api.ultra.internal:8443" + path, *args]
    return subprocess.run(cmd, capture_output=True, text=True).stdout


processes = []
try:
    with open("commerce.log", "w") as log:
        processes.append(subprocess.Popen([sys.executable, "-IBu", "server.py"],
                                          env=env, stdout=log, stderr=subprocess.STDOUT))
    for _ in range(50):
        try:
            socket.create_connection(("127.0.0.1", 17880), timeout=1).close()
            break
        except OSError:
            time.sleep(.1)
    else:
        raise RuntimeError("Commerce not ready")
    with open("api.log", "w") as log:
        processes.append(subprocess.Popen(["./cp-api"], env=api, stdout=log, stderr=subprocess.STDOUT))
    for _ in range(60):
        if request("/v1/config") == "200":
            break
        time.sleep(.25)
    else:
        raise RuntimeError("API not ready")
    # A fresh API can initially see the seeded negative balance. Wait for
    # its periodic refresh, then prove entitlement enforcement with no VM.
    for count, expected in ((9, ("429", "resource_exhausted")), (1, ("503", "no_capacity"))):
        for _ in range(20):
            status = request("/v1/boxes", "-H", "Content-Type: application/json", "-d",
                             json.dumps({"image": "alpine", "cpus": count}))
            code = json.loads(Path("body").read_bytes()).get("code")
            if (status, code) == expected:
                break
            if (status, code) != ("403", "insufficient_balance"):
                raise RuntimeError("unexpected grant response " + status)
            time.sleep(.5)
        else:
            raise RuntimeError("Commerce did not clear the initial negative balance")
        print("Create", count, "vCPU", status, code)
    audit = [json.loads(line) for line in Path("commerce.log").read_text().splitlines()]
    if (not any(e["kind"] == "mock-usage" and e["accepted"] == 1 for e in audit)
            or not any(e["kind"] == "mock-allocation" and e["open"] == 0 for e in audit)):
        raise RuntimeError("expected closed period and empty allocation snapshot")
finally:
    for proc in reversed(processes):
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
