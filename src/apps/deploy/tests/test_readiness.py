"""Exercise the offline reader with generated resources and synthetic attestations."""
from contextlib import nullcontext
from copy import deepcopy
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

from infra import run
from jobs import readiness, readiness_input, regions
from kubernetes import manifests
from release.entry import bind
from test_components import candidate
import test_entry
from test_ultra import EXAMPLE, stacks

SHARDS = [f"{n:02d}" for n in range(16)]
PHASES = ("bootstrap", "bound", "updated", "trial")
DIFF = ("missingSlices", "extraSlices", "duplicateSlices", "invalidIndexes")
COMMON = "batch phase ac object layer owner status reason sources next".split()
SENTINEL = "unregisteredSentinel"
RESPONSIBLE = {
    "AC1": "平台", "AC2": "平台", "AC3": "运维", "AC4": "API 与平台",
    "AC5": "账号与 API", "AC6": "账号与 API", "AC7": "账号与 API",
    "AC8": "API 与权益方", "AC9": "API 与权益方", "AC10": "平台证书方",
    "AC11": "Runner 与平台", "AC12": "API 与 Runner", "AC13": "控制面",
    "AC14": "Autoscaler", "AC15": "API 与 Autoscaler", "AC16": "API",
    "AC17": "账号、API、Runner 与权益方", "AC18": "运维与业务审批人",
}
SLICE_RESPONSIBLE = {"approved": "控制面", "compiled": "控制面", "immutable": "发布与平台",
                     "active": "发布与平台", "mounted": "平台", "loaded": "Autoscaler"}
OUTCOMES = {
    ("已通过", "留存"): {"INPUT_VALID", "SCOPE_MATCH", "MATCH", "SLICES_MATCH"},
    ("缺少供应", "核对供应"): {"MISMATCH"},
    ("需真实环境核实", "补证"): {"UNVERIFIED"},
    ("需真实环境核实", "另行核实"): {"OUT_OF_SCOPE", "NOT_DUE"},
    ("缺少供应", "核对来源映射"): {"API_BINDING_MISSING", "API_BINDING_DUPLICATE",
                             "API_BINDING_MISMATCH", "API_ENVFROM_FORBIDDEN"},
    ("需真实环境核实", "补齐该对象证明"): {"API_BINDINGS_UNKNOWN", "API_BINDINGS_PARTIAL",
                                   "SLICES_UNKNOWN", "SLICES_PARTIAL"},
    ("缺少供应", "核对该配置"): {"SLICES_INCOMPLETE", "SLICES_DUPLICATE", "SLICES_EXTRA", "SLICES_INVALID"},
}


def pod(component, issuer=False):
    inputs = stacks()
    inputs["gke"]["native_dispatch_port"] = 50052
    if issuer:
        inputs["gke"]["runner_issuer"] = "https://autoscaler.ultra.internal:8443"
    docs = manifests.resources(dict(component=component, environment="ultra"), candidate(), inputs)
    return docs[-1]["spec"]["template"]["spec"]


def binding(obj, container):
    def allowed(name):
        return name if name in manifests.API_SETTINGS else "OTHER"

    entries = []
    for item in container["env"]:
        source = item.get("valueFrom", {})
        name = allowed(item["name"])
        if name == "OTHER" and "secretKeyRef" not in source:
            continue
        if ("value" in item and "valueFrom" in item) or len(source) > 1:
            kind = "conflict"
        elif "secretKeyRef" in source:
            ref = source["secretKeyRef"]
            entries.append(dict(name=name, kind="secretKeyRef", key=allowed(ref["key"]),
                                secret="ultra-api" if ref["name"] == "ultra-api" else "OTHER",
                                required=not ref.get("optional", False)))
            continue
        else:
            kind = "literal" if "value" in item else "other"
        entries.append(dict(name=name, kind=kind, secret=None, key=None, required=None))
    return dict(object=obj, source="Map", coverage="complete", entries=entries,
                hasEnvFrom="envFrom" in container)


def scaler_projection(checks, spec, issuer):
    [container] = spec["containers"]
    env = container["env"]

    def matches(name, **source):
        return [e for e in env if e["name"] == name] == [dict(name=name, **source)]

    identity = (spec["serviceAccountName"] == "autoscaler-next"
                and matches("CP_ENV", value="ultra")
                and matches("CP_ULTRA_PROJECT", value=stacks()["gke"]["project"])
                and matches("POD_UID", valueFrom=dict(fieldRef=dict(fieldPath="metadata.uid")))
                and matches("CP_WORKLOAD_ACCOUNT", valueFrom=dict(fieldRef=dict(fieldPath="spec.serviceAccountName"))))
    config = (matches("CP_RELEASE_CHANNEL", value="release")
              and matches("CP_API_CA_FILE", value="/etc/boxlite/ultra/ca.crt")
              and matches("CP_SCALER_CONFIG", value="/etc/boxlite/pool.json")
              and matches("CP_SCALER_PEERS", value="autoscaler-peers.ultra.svc")
              and matches("OTEL_EXPORTER_OTLP_ENDPOINT", value="http://otel-collector.ultra.svc:4318"))
    flags = [e for e in env if e["name"] == "CP_RUNNER_ISSUER"]
    expected_flags = [dict(name="CP_RUNNER_ISSUER", value="1")] if issuer else []
    ports = [dict(containerPort=8081)]
    volumes = [dict(name="config", configMap=dict(name="ultra-pool")),
               dict(name="api-ca", secret=dict(secretName="ultra-api-ca", items=[dict(key="ca.crt", path="ca.crt")]))]
    mounts = [dict(name="config", mountPath="/etc/boxlite", readOnly=True),
              dict(name="api-ca", mountPath="/etc/boxlite/ultra", readOnly=True)]
    if issuer:
        identity = identity and spec.get("securityContext") == dict(runAsNonRoot=True, runAsUser=65532, fsGroup=65532)
        ports.append(dict(name="issuer", containerPort=8443))
        for name, source, files in [("issuer", "ultra-runner-issuer", ("issuer.crt", "issuer.key", "rpc-ca.crt")),
                                    ("issuer-tls", "ultra-autoscaler-tls", ("tls.crt", "tls.key"))]:
            volumes.append(dict(name=name, secret=dict(secretName=source, defaultMode=0o440,
                                                       items=[dict(key=f, path=f) for f in files])))
            mounts.append(dict(name=name, mountPath=f"/etc/boxlite/{name}", readOnly=True))
    row(checks, "identity")["same"] = identity
    row(checks, "config")["same"] = config and flags == expected_flags
    row(checks, "cache")["same"] = matches("CP_VALKEY_URL", value="redis://envoy.ultra.svc:6379")
    secret_keys = {"CP_DATABASE_URL", "CP_API_TOKEN", "CP_SCALER_READ_TOKEN",
                   "CP_SCALER_OPS_TOKEN", "CP_SCALER_RELEASE_TOKEN"}
    row(checks, "role")["same"] = (container["envFrom"] == [{"secretRef": {"name": "ultra-autoscaler"}}]
                                    and not any(e["name"] in secret_keys for e in env))
    row(checks, "ports")["same"] = container["ports"] == ports
    row(checks, "tls")["valid"] = spec["volumes"] == volumes
    row(checks, "mount")["valid"] = container["volumeMounts"] == mounts


def queue_projection(obj, version, approved, receipts, granted, counts, indexes, limit, end_version):
    """Reconcile synthetic per-shard observations before redacting the quantities."""
    def valid(value):
        try:
            regions.integer(value)
        except ValueError:
            return False
        return True

    def total(values):
        return all(map(valid, values)) and valid(sum(values)) and sum(values) <= limit

    within = valid(limit) and all(total(v) for v in (approved, receipts, granted, counts))
    for shard, plan, ack, actual, count, ids in zip(SHARDS, approved, receipts, granted, counts, indexes, strict=True):
        yield dict(object=obj, version=version, shard=shard, approved="A", observed="O",
                   grant=valid(plan) and valid(actual) and plan == actual,
                   receipt=valid(ack) and ack == plan,
                   physical=valid(count) and valid(actual) and count <= actual and count == len(ids) == len(set(ids)),
                   total=within, stable=version == end_version)


def request(phase="bootstrap", *, machines=(), issuer=False):
    scope = dict(source="A", env="ultra", project="P", region="R", modules=["network"])
    root = dict(batch="B", asOf="2026-01-01T00:00:00Z", phase=phase, scope=scope, observed=[], evidence=[])

    def prove(obj, *sources):
        for source in sources:
            root["evidence"].append(dict(batch="B", phase=phase, source=source, object=obj, mapped=True,
                                         at=root["asOf"], until="2026-01-01T00:00:01Z"))

    if phase != "scope":
        scope["modules"] = [name for env, name in run.discover() if env == "ultra"]
    for name in scope["modules"]:
        prove(name, "A", "O")
        root["observed"].append(dict(source="O", env="ultra", project="P", region="R",
                                     module=name, upstream=list(run.DEPENDENCIES[name])))
    if phase == "scope":
        return root

    def rows(obj, keys):
        prove(obj, "A", "O")
        return [dict(object=obj, key=key, approved="A", observed="O", present=True, valid=True, same=True)
                for key in keys.split()]

    deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
    source = deploy["autoscaler"]["pools"]["next"]
    source["slices"] = SHARDS.copy()
    compiled = regions.compile_pool("ultra", deploy, stacks(), 1)
    ops = Mock()

    def redis(action, *args):
        if action == "EVAL":
            redis.directory = list(args[-3::2])
            return 1
        return redis.directory
    ops.redis.side_effect = redis
    regions.publish(compiled, 0, ops)
    immutable, active = [json.loads(call.args[1]) for call in ops.config.call_args_list]

    def slices(obj, link, settings):
        prove(obj, link)
        return dict(source=link, coverage="complete", slices=settings["slices"].copy())

    prove("Pool", "Inventory")
    expected = dict(batch="B", phase=phase, pool="Pool", source="Inventory", api=["P1"],
                    scalers=["S1", "S2"], runners=list(machines), orgs=[])
    keys = "telemetry migration proxy directory source compiled immutable active projection slices inventory plans"
    if phase != "bootstrap":
        keys += " binding"
    if phase in ("updated", "trial"):
        keys += " transition"
    pool = dict(rows=rows("Pool", keys), approved=slices("Pool", "approved", source),
                compiled=slices("Pool", "compiled", compiled), immutable=slices("Pool", "immutable", immutable),
                active=slices("Pool", "active", active))
    api = dict(rows=rows("P1", "identity config primary cache entitlement tls ports directory loaded"), bindings=[])
    for obj in ["template", "P1"]:
        prove(obj, "Map")
        api["bindings"].append(binding(obj, pod("api")["containers"][0]))
    root.update(expected=expected, pool=pool, api=api, scalers=[])
    for obj in expected["scalers"]:
        checks = rows(obj, "identity config role primary cache tls ports mount loaded observe")
        scaler_projection(checks, pod("autoscaler", issuer), issuer)
        root["scalers"].append(dict(object=obj, rows=checks, mounted=slices(obj, "mounted", active),
                                    loaded=slices(obj, "loaded", active)))
    if phase in ("updated", "trial"):
        root["runners"] = []
        for obj in machines:
            root["runners"].extend(rows(obj, "identity certificate keyPair permissions host disk boot "
                                             "registration heartbeat capacity"))
    if phase == "trial":
        root["queues"] = []
        for obj, version in (("Q1", "V1"), ("Q2", "V2")):
            expected["orgs"].append(dict(object=obj, version=version))
            prove(obj, "A", "O")
            amounts = [1, 0] * 8 if obj == "Q1" else [0, 1] * 8
            root["queues"].extend(queue_projection(obj, version, amounts, amounts, amounts,
                                                    [0]*16, [()]*16, 8, version))
    return root


def row(rows, key, obj=None):
    return next(r for r in rows if r["key"] == key and (obj is None or r["object"] == obj))


def proof(root, obj, source):
    return next(r for r in root["evidence"] if (r["object"], r["source"]) == (obj, source))


def encode(root):
    return json.dumps(root, ensure_ascii=False).encode()


def stream_cases():
    good = request("scope")
    good.update(batch="B1")
    good["scope"]["source"], good["observed"][0]["source"] = "A1", "O1"
    for item in good["evidence"]:
        item.update(batch="B1", source=item["source"] + "1")
    pending = request()
    pending.update(batch="B2", observed=[], evidence=[dict(proof(pending, "Pool", "Inventory"), batch="B2")])
    pending["expected"]["batch"] = "B2"
    return [(encode(good), 0), (encode(pending), 1), (b"{}", 2)]


class Readiness(TestCase):
    def assert_outcome(self, result):
        ac, obj, reason = result["ac"], result["object"], result["reason"]
        name, _, key = obj.partition(".")
        owner = RESPONSIBLE[ac]
        if ac == "AC4" and name in ("S1", "S2", "S3", "scalers"):
            owner = "Autoscaler 与平台"
        if ac == "AC14" and (reason.startswith("SLICES_") or result["sources"] == [key]):
            owner = SLICE_RESPONSIBLE[key]
        self.assertEqual(result["owner"], owner, (ac, obj, reason))
        outcome = next(pair for pair, reasons in OUTCOMES.items() if reason in reasons)
        if key == "loaded" and reason.startswith("SLICES_") and reason != "SLICES_MATCH":
            action = "补齐该副本的完整加载证据" if reason in ("SLICES_PARTIAL", "SLICES_UNKNOWN") else "核对该副本的生效配置"
            outcome = outcome[0], action
        self.assertEqual((result["status"], result["next"]), outcome, (ac, obj, reason))

    def check(self, root, expected):
        stream = root if hasattr(root, "read") else io.BytesIO(root if isinstance(root, bytes) else encode(root))
        output = io.BytesIO()
        with (patch.object(run, "read", side_effect=AssertionError),
              patch.object(run, "cli", side_effect=AssertionError),
              patch("socket.socket", side_effect=AssertionError),
              patch("subprocess.Popen", side_effect=AssertionError)):
            code = readiness.main(stream, output)
        self.assertEqual(code, expected)
        return self.received(root, code, output.getvalue())

    def received(self, root, code, raw):
        self.assertNotIn(SENTINEL.encode(), raw)
        self.assertTrue(raw.endswith(b"\n"))
        records = [json.loads(line.decode("utf-8"), object_pairs_hook=readiness_input.distinct,
                              parse_constant=readiness_input.reject_number) for line in raw[:-1].split(b"\n")]
        self.assertIs(type(code), int)
        if code == 2:
            self.assertEqual(records, [dict(batch=None, phase=None, ac="AC1", object="input", layer="离线",
                                            owner="平台", status="无效", reason="INPUT_INVALID",
                                            sources=[], next="重建输入")])
            return records
        self.assertIn(code, (0, 1))
        source = json.loads(root) if isinstance(root, bytes) else root
        end = records.pop()
        self.assertEqual(list(end), ["batch", "complete", "rows", "code"])
        self.assertIs(end["complete"], True)
        self.assertIs(type(end["code"]), int)
        self.assertIs(type(end["rows"]), int)
        self.assertEqual(end, dict(batch=source["batch"], complete=True, rows=len(records), code=code))
        self.assertEqual({r["ac"] for r in records}, {f"AC{i}" for i in range(1, 19)})
        order = []
        for r in records:
            self.assertEqual((r["batch"], r["phase"]), (source["batch"], source["phase"]))
            extra = {"AC4": ["key", "index"], "AC14": list(DIFF)}.get(r["ac"], [])
            self.assertEqual(list(r), COMMON + extra)
            self.assertTrue(all(isinstance(r[k], str) for k in COMMON if k != "sources"))
            self.assertIn(r["layer"], ("离线", "实地"))
            self.assertTrue(all(isinstance(s, str) for s in r["sources"]))
            self.assertEqual(r["sources"], sorted(set(r["sources"])))
            self.assert_outcome(r)
            if r["ac"] == "AC14":
                computed = r["reason"] in {"SLICES_MATCH", "SLICES_INCOMPLETE", "SLICES_INVALID",
                                           "SLICES_DUPLICATE", "SLICES_EXTRA"}
                for key in DIFF:
                    if computed:
                        self.assertIsInstance(r[key], list)
                        kind = int if key == "invalidIndexes" else str
                        self.assertTrue(all(type(value) is kind for value in r[key]))
                    else:
                        self.assertIsNone(r[key])
            if r["ac"] == "AC4" and not r["reason"].startswith("API_BINDING_"):
                self.assertEqual((r["key"], r["index"]), (None, None))
            if r["ac"] == "AC4":
                self.assertTrue(r["index"] is None or type(r["index"]) is int)
                self.assertIn(r["key"], (None, *manifests.API_SETTINGS))
            order.append((int(r["ac"][2:]), r["object"], r["layer"], r["reason"], r["sources"],
                          r.get("key") or "", -1 if r.get("index") is None else r["index"], r["owner"], r["next"]))
        self.assertEqual(order, sorted(order))
        return records

    def find(self, records, obj, reason):
        matches = [r for r in records if r["object"] == obj and r["reason"] == reason]
        self.assertEqual(len(matches), 1, (obj, reason, matches))
        return matches[0]

    def test_scope_and_silent_make_entry(self):
        root = request("scope")
        rows = self.check(root, 0)
        self.assertEqual(len([r for r in rows if r["reason"] == "OUT_OF_SCOPE"]), 5)
        self.assertEqual(self.find(rows, "scope", "INPUT_VALID")["sources"], ["A", "O"])
        self.assertTrue(all(r["sources"] == ["A"] for r in rows if r["layer"] == "实地"))
        self.assertEqual(self.find(rows, "network", "SCOPE_MATCH")["sources"], ["A", "O"])
        self.assertEqual(sum(r["reason"] == "NOT_DUE" for r in rows), 16)
        for mapped, code, reason in [(True, 0, "SCOPE_MATCH"), (False, 1, "MISMATCH"),
                                     (None, 1, "UNVERIFIED"), (SENTINEL, 2, "INPUT_INVALID")]:
            root["evidence"][1]["mapped"] = mapped
            expected = self.check(root, code)
            obj = "input" if code == 2 else "network"
            self.assertEqual([r["reason"] for r in expected if r["object"] == obj], [reason])
            proc = subprocess.run(["make", "--no-print-directory", "cp-pool-readiness"],
                                  cwd=Path(__file__).resolve().parents[4], input=encode(root),
                                  capture_output=True, timeout=15)
            self.assertEqual(proc.returncode == 0, code == 0)
            self.assertNotIn(SENTINEL.encode(), proc.stdout + proc.stderr)
            output = list(map(json.loads, proc.stdout.splitlines()))
            if code != 2:
                self.assertEqual(output.pop()["code"], code)
            self.assertEqual(output, expected)

    def test_byte_limits_and_interruption(self):
        root = request("scope")
        raw = encode(root)
        for delta, code in [(-1, 0), (0, 0), (1, 2)]:
            self.check(raw.ljust(8388608 + delta), code)
        for depth in (7, 8, 9):
            stream = io.BytesIO(b"[" * depth + b'"[\\"{]"' + b"]" * depth)
            if depth <= 8:
                self.assertIsInstance(readiness_input.decode(stream), list)
            else:
                with self.assertRaises(ValueError):
                    readiness_input.decode(stream)
        for length in (1, 63, 64, 65):
            root["scope"]["project"] = root["observed"][0]["project"] = "P" * length
            self.check(root, 2 if length > 64 else 0)
        stream = Mock()
        stream.read.side_effect = OSError(SENTINEL)
        self.check(stream, 2)
        stream.read.assert_called_once_with(8388609)
        good = io.BytesIO()
        self.assertEqual(readiness.main(io.BytesIO(raw), good), 0)
        self.check(raw[:-5], 2)
        replay = io.BytesIO()
        self.assertEqual(readiness.main(io.BytesIO(raw), replay), 0)
        self.assertEqual(good.getvalue(), replay.getvalue())

    def complete_report(self, raw, code):
        out = io.BytesIO()
        self.assertEqual(readiness.main(io.BytesIO(raw), out), code)
        self.received(raw, code, out.getvalue())
        return out.getvalue()

    def test_short_writes_and_stream_failures(self):
        for raw, code in stream_cases():
            expected = self.complete_report(raw, code)
            for size in (1, 5, None):
                with self.subTest(code=code, limit=size):
                    data = io.BytesIO()

                    def short(chunk):
                        limit = size or max(1, len(chunk) // 2)
                        return data.write(chunk[:limit])

                    out = Mock(write=short)
                    self.assertEqual(readiness.main(io.BytesIO(raw), out), code)
                    self.assertEqual(data.getvalue(), expected)
                    out.flush.assert_called_once_with()
                    out.close.assert_not_called()

            for offset in (0, 5, len(expected) // 2, len(expected) - 1):
                for failure in (0, None, -1, True, 1.5, len(expected) + 1, BrokenPipeError(SENTINEL),
                                BlockingIOError(SENTINEL), ValueError(SENTINEL), RuntimeError(SENTINEL)):
                    with self.subTest(code=code, offset=offset, failure=failure):
                        data = io.BytesIO()
                        failures = 0

                        def interrupt(chunk):
                            nonlocal failures
                            remaining = offset - data.tell()
                            if remaining:
                                return data.write(chunk[:remaining])
                            failures += 1
                            if isinstance(failure, Exception):
                                raise failure
                            return failure

                        out = Mock(write=interrupt)
                        self.assertEqual(readiness.main(io.BytesIO(raw), out), 2)
                        self.assertEqual(failures, 1)
                        out.flush.assert_not_called()
                        self.assertEqual(data.getvalue(), expected[:offset])
                        self.assertEqual(self.complete_report(raw, code), expected)
            for failure in (BrokenPipeError(SENTINEL), ValueError(SENTINEL), RuntimeError(SENTINEL)):
                with self.subTest(code=code, flush=failure):
                    data = io.BytesIO()
                    out = Mock(write=data.write, flush=Mock(side_effect=failure))
                    self.assertEqual(readiness.main(io.BytesIO(raw), out), 2)
                    out.flush.assert_called_once_with()
                    self.assertEqual(data.getvalue(), expected)
                    self.assertEqual(self.complete_report(raw, code), expected)

    def test_completion_requires_eof_and_matching_process_status(self):
        for raw, code in stream_cases()[:2]:
            report = self.complete_report(raw, code)
            lines = report.splitlines(keepends=True)
            self.assertEqual(len(lines) - 1, 23 + code)
            for status in (None, False, 1 - code, 2, 120, -13):
                with self.subTest(status=status), self.assertRaises(AssertionError):
                    self.received(raw, status, report)
            body, end = b"".join(lines[:-1]), lines[-1]
            invalid = [body, report[:-1], report + end, report + b"x\n", report + b"\xff\n",
                       lines[1] + lines[0] + b"".join(lines[2:]),
                       report.replace(b'"ac"', b'"ac":"AC1","ac"', 1),
                       report.replace(b'"phase":"scope"', b'"phase":"bound"', 1)
                       if code == 0 else report.replace(b'"phase":"bootstrap"', b'"phase":"bound"', 1)]
            for change in [dict(batch="Other"), dict(rows=0), dict(rows=float(len(lines)-1)),
                           dict(code=1-code), dict(code=bool(code)), dict(complete=1), dict(extra=True)]:
                invalid.append(body + encode(dict(json.loads(end), **change)) + b"\n")
            for i, data in enumerate(invalid):
                with self.subTest(code=code, case=i), self.assertRaises((AssertionError, ValueError)):
                    self.received(raw, code, data)

    def test_cli_and_make_reject_a_closed_pipe_without_retry(self):
        root = Path(__file__).resolve().parents[4]
        env = dict(os.environ, PYTHONPATH="src/apps:src/apps/deploy", LC_ALL="C")
        cli = [sys.executable, "-B", "-m", "jobs.readiness"]
        commands = [cli, ["make", "--no-print-directory", "cp-pool-readiness"]]
        if shutil.which("gmake"):
            commands.append(["gmake", "--no-print-directory", "cp-pool-readiness"])
        for raw, code in stream_cases():
            expected = self.complete_report(raw, code)
            for command in commands:
                with self.subTest(code=code, command=command[0]):
                    reader, writer = os.pipe()
                    os.close(reader)
                    with os.fdopen(writer, "wb") as closed:
                        proc = subprocess.run(command, cwd=root, env=env, input=raw, stdout=closed,
                                              stderr=subprocess.PIPE, timeout=15)
                    if command == cli:
                        self.assertEqual((proc.returncode, proc.stderr), (2, b""))
                    else:
                        self.assertNotEqual(proc.returncode, 0)
                        self.assertIn(b"Error 2", proc.stderr)
                        for text in (b"120", b"BrokenPipe", b"Traceback", SENTINEL.encode()):
                            self.assertNotIn(text, proc.stderr)
                    replay = subprocess.run(command, cwd=root, env=env, input=raw, capture_output=True, timeout=15)
                    if command == cli:
                        self.assertEqual((replay.returncode, replay.stderr), (code, b""))
                    else:
                        self.assertEqual(replay.returncode == 0, code == 0)
                    self.assertEqual(replay.stdout, expected)

    def assert_orphan_delta(self, root, code=1):
        before = self.check(root, code)
        self.assertFalse(any(r["object"] == "evidence" for r in before))
        extra = dict(root["evidence"][0], source=SENTINEL)
        root["evidence"].append(extra)
        after = self.check(root, 1)
        orphan = self.find(after, "evidence", "MISMATCH")
        self.assertEqual((orphan["ac"], orphan["sources"]), ("AC1", []))
        after.remove(orphan)
        self.assertEqual(after, before)
        root["evidence"].pop()
        self.assertEqual(self.check(root, code), before)
        return before

    def test_partial_scope_only_probes_selected_ultra_files(self):
        root = request("scope")
        expected = self.complete_report(encode(root), 0)
        with (TemporaryDirectory() as tmp, patch.object(run, "REPOSITORY", Path(tmp)),
              patch.object(run, "ROOT", Path(tmp) / "infra")):
            run.ROOT.mkdir()
            network = run.ROOT / "network"

            def missing():
                rows = self.assert_orphan_delta(root)
                self.find(rows, "scope", "UNVERIFIED")
                self.assertFalse(any(r["reason"] == "SCOPE_MATCH" for r in rows))

            with self.subTest(missing="selected"):
                missing()
            network.mkdir()
            for name in ("Pulumi.yaml", "Pulumi.ultra.yaml"):
                (network / name).touch()
            with self.subTest(missing="unselected"):
                self.assertEqual(self.complete_report(encode(root), 0), expected)
                self.assertEqual(len(self.assert_orphan_delta(root, 0)), 23)
            gke = run.ROOT / "gke"
            gke.mkdir()
            (run.ROOT / SENTINEL).mkdir()
            (network / "Pulumi.stage.yaml").symlink_to("missing")
            for name in ("Pulumi.yaml", "Pulumi.ultra.yaml"):
                (gke / name).symlink_to("missing")
                with self.subTest(unselected_link=name):
                    self.assertEqual(self.complete_report(encode(root), 0), expected)
                (gke / name).unlink()
                (gke / name).touch()
                target = network / name
                target.unlink()
                with self.subTest(missing=name):
                    missing()
                target.mkdir()
                with self.subTest(directory=name):
                    missing()
                target.rmdir()
                target.touch()

            scan, stat, opened = os.scandir, os.stat, os.open
            identity = gke.stat()

            def guard(operation):
                def checked(path, *args, **kwargs):
                    if path in ("gke", SENTINEL, "Pulumi.stage.yaml"):
                        raise PermissionError(SENTINEL)
                    return operation(path, *args, **kwargs)
                return checked

            def guarded_scan(directory):
                if os.path.samestat(os.fstat(directory), identity):
                    raise PermissionError(SENTINEL)
                if not os.path.samestat(os.fstat(directory), stat(run.ROOT)):
                    return scan(directory)
                with scan(directory) as entries:
                    values = list(entries)
                for i, entry in enumerate(values):
                    if entry.name != "network":
                        blocked = Mock(is_dir=Mock(side_effect=AssertionError))
                        blocked.name = entry.name
                        values[i] = blocked
                return nullcontext(values)

            with (patch("os.stat", guard(stat)), patch("os.open", guard(opened)),
                  patch("os.scandir", guarded_scan)):
                self.assertEqual(self.complete_report(encode(root), 0), expected)

            (network / "Pulumi.yaml").unlink()
            for change in [dict(object="gke"), dict(batch="Other"), dict(phase="trial"), dict(source="Other")]:
                with self.subTest(change=change), patch.dict(root["evidence"][1], change):
                    rows = self.check(root, 1)
                    self.find(rows, "evidence", "MISMATCH")
                    self.find(rows, "network", "UNVERIFIED")
            root["observed"].append(dict(root["observed"][0], module="gke", upstream=["network"]))
            root["evidence"].append(dict(root["evidence"][1], object="gke"))
            root["evidence"][1]["mapped"] = False
            rows = self.check(root, 1)
            for obj in ("scope", "network", "evidence"):
                self.find(rows, obj, "MISMATCH")
            self.find(rows, "scope", "UNVERIFIED")

    def test_catalogue_read_errors_precede_invalid_declarations(self):
        raw = encode(request("scope"))
        self.check(raw, 0)
        with self.subTest(read="catalogue"), patch.object(run, "discover", side_effect=OSError(SENTINEL)):
            self.check(raw, 2)
        with self.subTest(read="root"), patch.object(run, "ROOT", Path(__file__)):
            self.check(raw, 2)
        scan = os.scandir

        def deny_network(path):
            if os.path.samestat(os.stat(path), (run.ROOT / "network").stat()):
                raise PermissionError(SENTINEL)
            return scan(path)

        with self.subTest(read="module"), patch("os.scandir", deny_network):
            self.check(raw, 2)

        stat = os.stat

        def project_stat(path, **kwargs):
            if path == denied.name and os.path.samestat(os.fstat(kwargs["dir_fd"]), stat(denied.parent)):
                raise PermissionError(SENTINEL)
            return stat(path, **kwargs)

        with (TemporaryDirectory() as tmp, patch.object(run, "REPOSITORY", Path(tmp)),
              patch.object(run, "ROOT", Path(tmp) / "infra")):
            run.ROOT.mkdir()
            for name in run.DEPENDENCIES:
                folder = run.ROOT / name
                folder.mkdir()
                (folder / "Pulumi.yaml").touch()
                (folder / "Pulumi.ultra.yaml").touch()
            self.check(raw, 0)
            stack = run.ROOT / "network" / "Pulumi.ultra.yaml"
            stack.unlink()
            self.find(self.check(raw, 1), "scope", "UNVERIFIED")
            with self.subTest(declaration="directory"):
                stack.mkdir()
                self.find(self.check(raw, 1), "scope", "UNVERIFIED")
            stack.rmdir()
            with self.subTest(declaration="symlink"):
                stack.symlink_to("Pulumi.yaml")
                self.find(self.check(raw, 1), "scope", "UNVERIFIED")
            stack.unlink()
            stack.touch()
            # Exchange faults so the outcome is independent of directory order.
            both = request("scope")
            both["scope"]["modules"].append("gke")
            both["observed"].append(dict(both["observed"][0], module="gke", upstream=["network"]))
            both["evidence"].extend(dict(item, object="gke") for item in both["evidence"][:2])
            self.find(self.check(both, 0), "gke", "SCOPE_MATCH")
            for missing, peer in [("network", "gke"), ("gke", "network")]:
                manifest = run.ROOT / missing / "Pulumi.yaml"
                manifest.unlink()
                rows = self.assert_orphan_delta(both)
                self.find(rows, "scope", "UNVERIFIED")
                if missing == "network":
                    self.find(rows, "gke", "UNVERIFIED")
                else:
                    self.find(rows, "network", "SCOPE_MATCH")
                denied = run.ROOT / peer / "Pulumi.yaml"
                with self.subTest(missing=missing), patch("os.stat", project_stat):
                    self.check(both, 2)
                manifest.touch()
                with patch("os.stat", project_stat):
                    self.check(raw, 0 if peer == "gke" else 2)
            self.check(raw, 0)
            module = run.ROOT / "network"
            with TemporaryDirectory() as outside:
                for target in (module, module / "Pulumi.yaml", module / "Pulumi.ultra.yaml"):
                    with self.subTest(link=target.name):
                        moved = target.rename(Path(outside) / target.name)
                        target.symlink_to(moved, target_is_directory=moved.is_dir())
                        try:
                            self.find(self.check(raw, 1), "scope", "UNVERIFIED")
                        finally:
                            target.unlink()
                            moved.rename(target)

                # Replace the path as enumeration begins. The active scan
                # must still see the original directory. A fresh scan must fail.
                identity = module.stat()
                saved = Path(outside) / "saved"
                replacement = Path(outside) / "empty"
                replacement.mkdir()

                def replace_at_scan(directory):
                    if os.path.samestat(os.stat(directory), identity):
                        module.rename(saved)
                        module.symlink_to(replacement, target_is_directory=True)
                    return scan(directory)

                with patch("os.scandir", replace_at_scan):
                    self.check(raw, 0)
                self.assertTrue(module.is_symlink())
                self.find(self.check(raw, 1), "scope", "UNVERIFIED")
                module.unlink()
                saved.rename(module)
            self.check(raw, 0)

    def test_malformed_requests_fail_without_echo(self):
        raw = encode(request("scope"))
        for value in [b"", b"\xef\xbb\xbf" + raw, raw + b"{}", raw + b"\xff", b"null", b"[]",
                      raw.replace(b'"B"', b'"\\ud800"'), raw.replace(b'"batch"', b'"b\\u0061tch":"Z","batch"'),
                      raw.replace(b'"mapped"', b'"mapped":null,"mapped"'),
                      raw.replace(b"2026-01-01", b"2026-02-29"), raw.replace(b"T00", b"T24"),
                      *(raw.replace(b"true", v) for v in [b"1", b"NaN", b"Infinity", b"-Infinity", b'"true"'])]:
            self.check(value, 2)
        for key in ("expected", "inventory", "sourceText", "publication", "secret", "phaseGroups"):
            self.check(dict(request("scope"), **{key: SENTINEL}), 2)

    def test_exact_phase_groups_and_coverage(self):
        for phase, count in zip(PHASES, [12, 13, 14, 14]):
            base = request(phase, machines=["M1"] if phase in ("updated", "trial") else [])
            self.assertEqual(len(base["pool"]["rows"]), count)
            result = self.check(base, 0)
            self.assertTrue(all(r["status"] != "已通过" for r in result if r["layer"] == "实地"))
            self.assertEqual(sum(r["reason"] == "SLICES_MATCH" for r in result), 8)
            for key in ("api", "scalers", "pool", "expected", "runners", "queues"):
                root = deepcopy(base)
                if key in root:
                    del root[key]
                else:
                    root[key] = []
                self.check(root, 2)
            for key, value in (("batch", "other"), ("phase", "scope"), ("pool", "OtherPool"), ("source", "Other")):
                root = deepcopy(base)
                del root["expected"][key]
                self.check(root, 2)
                for invalid in [None, [], "", "bad-id"]:
                    root["expected"][key] = invalid
                    self.check(root, 2)
                root["expected"][key] = value
                rows = self.check(root, 1)
                self.assertFalse(any(r["reason"].startswith("SLICES_") for r in rows))
                if key in ("batch", "phase"):
                    self.find(rows, "expected", "MISMATCH")
                else:
                    self.find(rows, "expected", "UNVERIFIED")
            root = deepcopy(base)
            missing = root["pool"]["rows"].pop()
            self.find(self.check(root, 1), "Pool." + missing["key"], "UNVERIFIED")
            root["pool"]["rows"].append(dict(missing, key="transition" if count < 14 else "other"))
            self.check(root, 2)
            root["pool"]["rows"][-1] = root["pool"]["rows"][0]
            self.check(root, 2)
        self.check(request("updated"), 0)
        self.check(request("trial"), 1)
        self.check(dict(request("updated"), runners={"rows": []}), 2)

    def test_independent_sources_and_authorized_objects(self):
        subset = request("scope")
        subset["scope"]["modules"].append("gke")
        subset["observed"].append(dict(subset["observed"][0], module="gke", upstream=["network"]))
        subset["evidence"].append(dict(proof(subset, "network", "O"), object="gke"))
        records = self.check(subset, 1)
        self.find(records, "network", "SCOPE_MATCH")
        self.assertEqual(self.find(records, "gke", "UNVERIFIED")["sources"], ["O"])
        subset["evidence"].append(dict(proof(subset, "network", "A"), object="gke"))
        self.find(self.check(subset, 0), "gke", "SCOPE_MATCH")
        for item in (subset["scope"], subset["observed"][1]):
            with patch.dict(item, env="stage"):
                self.check(subset, 2)

        base = request()
        without_inventory = deepcopy(base)
        without_inventory["evidence"].remove(proof(without_inventory, "Pool", "Inventory"))
        self.find(self.check(without_inventory, 1), "expected", "UNVERIFIED")
        pool = without_inventory["pool"]
        inventory = row(pool["rows"], "inventory")
        lists = [pool[link]["source"] for link in ("approved", "compiled", "immutable", "active")]
        for source in (inventory["observed"], inventory["approved"], *lists):
            with self.subTest(inventory=source):
                without_inventory["expected"]["source"] = source
                records = self.check(without_inventory, 1)
                self.find(records, "expected", "MISMATCH")
                self.assertFalse(any(r["object"] == "expected" and r["reason"] == "MATCH" for r in records))
                self.assertEqual({r["ac"] for r in records if r["layer"] == "离线"}, {"AC1", "AC2"})
                self.assertFalse(any(r["reason"].startswith("SLICES_") for r in records))
        # A misplaced Row still names its own object. Check both sides of the
        # evidence pair before the group comparison can discard that Row.
        root = request("trial", machines=["M1"])
        for group, submitted in (("api", root["api"]["rows"]), ("scalers", root["scalers"][1]["rows"]),
                                 ("runners", root["runners"])):
            misplaced = dict(submitted[0], object=root["expected"]["pool"])
            submitted.append(misplaced)
            records = self.check(root, 1)
            self.find(records, "expected", "MATCH")
            self.find(records, group, "MISMATCH")
            for field in ("approved", "observed"):
                with self.subTest(group=group, field=field), patch.dict(misplaced, {field: root["expected"]["source"]}):
                    records = self.check(root, 1)
                    self.find(records, "expected", "MISMATCH")
                    self.assertEqual({r["ac"] for r in records if r["layer"] == "离线"}, {"AC1", "AC2"})
            submitted.pop()
        # An identical label on another object has its own proof.
        independent = deepcopy(base)
        proof(independent, "Pool", "Inventory")["source"] = "Map"
        independent["expected"]["source"] = "Map"
        self.find(self.check(independent, 0), "expected", "MATCH")
        for name, value in [("batch", "B2"), ("phase", "scope"), ("object", "S1"),
                            ("at", "2026-01-01T00:00:01Z"), ("until", base["asOf"]), ("mapped", None)]:
            root = deepcopy(base)
            proof(root, "Pool", "Inventory")[name] = value
            records = self.check(root, 1)
            self.find(records, "expected", "UNVERIFIED")
            self.assertFalse(any(r["object"] == "S1.loaded" for r in records))
        for group, field, other in [("scope", "modules", ["network"]), ("expected", "api", []),
                                    ("expected", "scalers", ["S1"]), ("expected", "orgs", [dict(object="Q", version="V")])]:
            root = deepcopy(base)
            root[group][field] = other
            self.check(root, 1)
        for field, value in [("project", "P2"), ("region", "R2"), ("source", "A"), ("upstream", ["gke"])]:
            root = deepcopy(base)
            root["observed"][0][field] = value
            self.find(self.check(root, 1), root["observed"][0]["module"], "MISMATCH")
        root = deepcopy(base)
        root["scope"]["modules"].remove("network")
        self.find(self.check(root, 1), "gke", "MISMATCH")
        root = deepcopy(base)
        root["evidence"].remove(proof(root, "gke", "A"))
        records = self.check(root, 1)
        self.find(records, "gke", "UNVERIFIED")
        self.find(records, "observability", "UNVERIFIED")
        self.find(records, "valkey", "SCOPE_MATCH")
        self.assertFalse(any(r["reason"] == "SCOPE_MATCH" and r["object"] == "observability" for r in records))
        self.find(records, "expected", "UNVERIFIED")
        self.assertFalse(any(r["object"] == "S1.loaded" for r in records))
        proof(root, "network", "O")["mapped"] = False
        records = self.check(root, 1)
        self.find(records, "network", "MISMATCH")
        self.find(records, "valkey", "UNVERIFIED")
        next(item for item in root["observed"] if item["module"] == "observability")["region"] = "R2"
        records = self.check(root, 1)
        for reason in ("MISMATCH", "UNVERIFIED"):
            self.find(records, "observability", reason)
        with patch.object(run, "DEPENDENCIES", dict(reversed(run.DEPENDENCIES.items()))):
            self.check(base, 0)
        with patch.object(run, "discover", return_value=[("ultra", "network")]):
            self.find(self.check(base, 1), "gke", "MISMATCH")
        with patch.object(run, "discover", side_effect=ValueError(SENTINEL)):
            self.find(self.check(base, 1), "scope", "UNVERIFIED")
        for path in [("observed",), ("evidence",), ("scope", "modules"), ("expected", "api"),
                     ("api", "rows"), ("api", "bindings"), ("scalers",)]:
            root = deepcopy(base)
            group = root
            for field in path:
                group = group[field]
            group.append(group[0])
            self.check(root, 2)
        root = deepcopy(base)
        root["evidence"].append(dict(root["evidence"][0], object=SENTINEL, source=SENTINEL))
        self.find(self.check(root, 1), "evidence", "MISMATCH")
        root = request("updated", machines=["M1", "M2", "M3"])
        for item in root["runners"]:
            if item["object"] == "M3":
                item.update(object=SENTINEL, observed=SENTINEL)
        records = self.check(root, 1)
        self.find(records, "M3.identity", "UNVERIFIED")
        self.find(records, "runners", "MISMATCH")

    def test_submitted_references_survive_version_and_replica_conflicts(self):
        base = request("trial", machines=["M1"])
        self.assertEqual(len(base["queues"]), 32)

        def dedicate(root, item):
            for role in ("approved", "observed"):
                original = proof(root, item["object"], item[role])
                item[role] += "Single"
                root["evidence"].append(dict(original, source=item[role]))

        for shared in (True, False):
            for case in ("matching", "wrong", "moved", "mixed"):
                for receipt, first in ([(v, f) for v in (True, False, None) for f in (True, False)]
                                       if case == "mixed" else [(True, False)]):
                    with self.subTest(shared=shared, case=case, receipt=receipt, first=first):
                        root = deepcopy(base)
                        left, right = root["scalers"]
                        target = root["queues"][0]
                        if case == "moved":
                            target = row(left["rows"], "identity")
                            left["rows"].remove(target)
                            right["rows"].append(target)
                        if case == "mixed":
                            target["receipt"] = receipt
                            target = dict(target, version="V2", receipt=True)
                            root["queues"].insert(0 if first else len(root["queues"]), target)
                        if case == "wrong":
                            target["version"] = "V2"
                        if not shared:
                            dedicate(root, target)
                        rows = self.assert_orphan_delta(root, int(case != "matching"))
                        self.assertEqual(len(rows), 119 + int(case in ("wrong", "moved") or receipt is None))
                        for other in ("Q1.01", "Q2.00", "S2.identity"):
                            self.find(rows, other, "MATCH")
                        if case == "moved":
                            self.find(rows, "scalers", "MISMATCH")
                            self.find(rows, "S1.identity", "UNVERIFIED")
                            left["rows"].append(target)
                            self.check(root, 2)
                        reasons = ["MATCH"] if case in ("matching", "moved") else ["MISMATCH"]
                        if case == "wrong" or receipt is None:
                            reasons.append("UNVERIFIED")
                        self.assertEqual([r["reason"] for r in rows if r["object"] == "Q1.00"], reasons)
                        expected = [] if case == "wrong" else (
                            ["ASingle", "OSingle"] if not shared and case == "matching" else ["A", "O"])
                        self.assertEqual(self.find(rows, "Q1.00", reasons[0])["sources"], expected)

        root = deepcopy(base)
        item = root["queues"][0]
        dedicate(root, item)
        item["version"] = "V2"
        observed = proof(root, "Q1", item["observed"])
        for change in [dict(batch="Other"), dict(phase="scope"), dict(object="Q2"), dict(source="Other")]:
            with self.subTest(change=change), patch.dict(observed, change):
                self.find(self.check(root, 1), "evidence", "MISMATCH")
        with patch.dict(observed, until=root["asOf"]):
            self.find(self.assert_orphan_delta(root), "scope", "UNVERIFIED")
        item["version"] = "V1"
        with patch.dict(item, observed=item["approved"]):
            rows = self.check(root, 1)
            self.find(rows, "evidence", "MISMATCH")
            self.find(rows, "Q1.00", "MISMATCH")
        approved = proof(root, "Q1", item["approved"])
        item["object"] = approved["object"] = observed["object"] = SENTINEL
        rows = self.check(root, 1)
        self.find(rows, "queues", "MISMATCH")
        self.find(rows, "evidence", "MISMATCH")
        root["expected"]["batch"] = "Other"
        rows = self.check(root, 1)
        self.find(rows, "expected", "MISMATCH")
        self.assertFalse(any(r["object"] in ("queues", "evidence", "Q1.00") for r in rows))

    def test_first_binding_history_and_migration_proofs(self):
        # Each later step attests to both its result and its order relative to the previous one.
        bootstrap = request()
        for group, key in ((bootstrap["pool"], "telemetry"), (bootstrap["pool"], "migration"),
                           (bootstrap["pool"], "proxy"), (bootstrap["pool"], "directory"),
                           (bootstrap["api"], "loaded"), *((s, "loaded") for s in bootstrap["scalers"])):
            item = row(group["rows"], key)
            target = item["object"] + "." + key
            for field in ("valid", "present"):
                for value, reason in [(False, "MISMATCH"), (None, "UNVERIFIED")]:
                    with self.subTest(target=target, field=field, value=value), patch.dict(item, {field: value}):
                        self.find(self.check(bootstrap, 1), target, reason)
                with self.subTest(target=target, missing=field), patch.dict(item):
                    del item[field]
                    self.check(bootstrap, 2)

        for plans, reason in [([], "MATCH"), (["floor"], "MISMATCH"), (["takeover"], "MISMATCH"),
                              (None, "UNVERIFIED")]:
            root = request()
            row(root["pool"]["rows"], "plans")["valid"] = None if plans is None else not plans
            self.find(self.check(root, int(reason != "MATCH")), "Pool.plans", reason)

        op = test_entry.request(component="runner", action="bind")
        before = test_entry.status(mode="observe", stable_candidate_tag=None, stable_manifest_sha256=None,
                                   instances=0, unresolved=False, verified=True, revision=11)
        after = dict(before, revision=12, stable_candidate_tag=op["tag"], stable_manifest_sha256=op["sha256"])
        client = Mock()
        client.scaler.side_effect = [before, {}, after]
        observed = bind(client, op)
        write = client.scaler.call_args_list[1].kwargs
        expected = dict(request_id=write["request_id"], release_id=write["release_id"],
                        revision=write["expected_revision"] + 1)
        receipt = dict(request_id=op["request_id"], release_id=op["release_id"],
                       revision=observed["after"]["revision"])
        for change in ({}, {"request_id": "different"}, {"release_id": "different"}, {"revision": 11},
                       {"revision": 13}):
            root = request("bound")
            row(root["pool"]["rows"], "binding")["same"] = dict(receipt, **change) == expected
            self.find(self.check(root, int(bool(change))), "Pool.binding", "MISMATCH" if change else "MATCH")

        for phase, key, field in [("bootstrap", "plans", "valid"), ("bootstrap", "inventory", "same"),
                                  ("bound", "binding", "same"), ("updated", "binding", "valid"),
                                  ("updated", "transition", "same"), ("updated", "inventory", "present"),
                                  ("bootstrap", "migration", "same"), ("updated", "active", "same")]:
            root = request(phase)
            item = row(root["pool"]["rows"], key)
            for value, reason in [(False, "MISMATCH"), (None, "UNVERIFIED")]:
                item[field] = value
                self.find(self.check(root, 1), "Pool." + key, reason)
            del item[field]
            self.check(root, 2)
        root = request()
        item = row(root["pool"]["rows"], "migration")
        item.update(valid=None, same=False)
        records = self.check(root, 1)
        for reason in ("MISMATCH", "UNVERIFIED"):
            self.assertEqual(self.find(records, "Pool.migration", reason)["ac"], "AC3")
        item["manifest"] = SENTINEL
        self.check(root, 2)

    def test_api_template_and_pods_check_every_reference_before_deduplication(self):
        base = request()
        self.check(base, 0)
        for pos, obj in enumerate(["template", "P1"]):
            container = pod("api")["containers"][0]
            refs = [v for v in container["env"] if "secretKeyRef" in v.get("valueFrom", {})]
            self.assertEqual(len(refs), 9)
            for i, ref in enumerate(refs):
                root = deepcopy(base)
                name = ref["name"]
                plain = dict(name=name, value=SENTINEL)
                raw = container["env"].copy()
                at = raw.index(ref)
                raw.pop(at)
                root["api"]["bindings"][pos] = binding(obj, dict(container, env=raw))
                missing = self.find(self.check(root, 1), obj, "API_BINDING_MISSING")
                self.assertEqual((missing["key"], missing["index"]), (name, None))
                source = ref["valueFrom"]["secretKeyRef"]
                changes = [dict(ref, valueFrom=dict(secretKeyRef=dict(source, **fields)))
                           for fields in (dict(optional=True), dict(name=SENTINEL), dict(key=refs[i-1]["name"]))]
                for item, kind in [(plain, "literal"), (dict(ref, value=SENTINEL), "conflict"),
                                   (dict(name=name, valueFrom=dict(fieldRef={})), "other"),
                                   *((changed, "secretKeyRef") for changed in changes)]:
                    env = raw.copy()
                    env.insert(at, item)
                    projected = binding(obj, dict(container, env=env))
                    self.assertNotIn(SENTINEL.encode(), encode(projected))
                    self.assertEqual(projected["entries"][i]["kind"], kind)
                    root["api"]["bindings"][pos] = projected
                    bad = self.find(self.check(root, 1), obj, "API_BINDING_MISMATCH")
                    self.assertEqual((bad["key"], bad["index"], bad["owner"]), (name, i, "API 与平台"))
                for offset in (0, 1):
                    env = container["env"].copy()
                    env.insert(at + offset, plain)
                    projected = binding(obj, dict(container, env=env))
                    self.assertNotIn(SENTINEL.encode(), encode(projected))
                    root["api"]["bindings"][pos] = projected
                    result = self.check(root, 1)
                    for reason, index in [("API_BINDING_DUPLICATE", i+1), ("API_BINDING_MISMATCH", i+offset)]:
                        bad = self.find(result, obj, reason)
                        self.assertEqual((bad["key"], bad["index"]), (ref["name"], index))
            root = deepcopy(base)
            unknown = dict(name=SENTINEL, valueFrom=dict(secretKeyRef=dict(name=SENTINEL, key=SENTINEL)))
            extra = deepcopy(refs[0])
            extra["valueFrom"]["secretKeyRef"]["optional"] = True
            container["env"].extend([extra, refs[0], unknown])
            item = binding(obj, dict(container, envFrom=[]))
            self.assertNotIn(SENTINEL.encode(), encode(item))
            root["api"]["bindings"][pos] = item
            entries = item["entries"]
            records = self.check(root, 1)
            self.find(records, obj, "API_ENVFROM_FORBIDDEN")
            self.assertEqual([r["index"] for r in records if r["reason"] == "API_BINDING_DUPLICATE"], [9, 10])
            self.assertEqual([(r["key"], r["index"]) for r in records if r["reason"] == "API_BINDING_MISMATCH"],
                             [(None, 11), (entries[0]["name"], 9)])
            item.update(coverage="partial", entries=entries[9:])
            del item["hasEnvFrom"]
            records = self.check(root, 1)
            self.find(records, obj, "API_BINDINGS_PARTIAL")
            self.find(records, obj, "API_BINDING_DUPLICATE")
            self.assertFalse(any(r["reason"] == "API_BINDING_MISSING" for r in records))
            item["coverage"] = "unknown"
            self.check(root, 2)
            del item["entries"]
            self.find(self.check(root, 1), obj, "API_BINDINGS_UNKNOWN")
        root = deepcopy(base)
        root["api"]["bindings"].pop(0)
        self.find(self.check(root, 1), "template", "API_BINDINGS_UNKNOWN")
        del root["api"]["bindings"]
        self.check(root, 2)
        for change in [dict(key=SENTINEL), dict(required=None), dict(kind="literal"), dict(value=SENTINEL)]:
            root = deepcopy(base)
            root["api"]["bindings"][0]["entries"][0].update(change)
            self.check(root, 2)

    def test_both_scalers_and_each_machine_need_current_evidence(self):
        for issuer in [False, True]:
            base = request("updated", machines=["M1", "M2"], issuer=issuer)
            self.check(base, 0)
            for i in (0, 1):
                spec = pod("autoscaler", issuer)
                [container] = spec["containers"]
                env = {e["name"]: e for e in container["env"]}
                errors = [("identity", spec, "serviceAccountName", "api"),
                          ("identity", env["CP_ENV"], "value", "stage"),
                          ("identity", env["CP_ULTRA_PROJECT"], "value", SENTINEL),
                          ("cache", env["CP_VALKEY_URL"], "value", SENTINEL),
                          ("config", env["CP_RELEASE_CHANNEL"], "value", "mock"),
                          ("role", container["envFrom"][0]["secretRef"], "name", "ultra-api"),
                          ("tls", spec["volumes"][1]["secret"], "secretName", "OTHER"),
                          ("ports", container["ports"][-1], "containerPort", 8080)]
                for field in ("POD_UID", "CP_WORKLOAD_ACCOUNT"):
                    errors.append(("identity", env[field]["valueFrom"]["fieldRef"], "fieldPath", "metadata.name"))
                if issuer:
                    for field, value in [("runAsNonRoot", False), ("runAsUser", 0), ("fsGroup", 0)]:
                        errors.append(("identity", spec["securityContext"], field, value))
                for field in ("CP_SCALER_CONFIG", "CP_SCALER_PEERS", "CP_API_CA_FILE", "OTEL_EXPORTER_OTLP_ENDPOINT"):
                    errors.append(("config", env[field], "value", SENTINEL))
                without_flag = [e for e in container["env"] if e["name"] != "CP_RUNNER_ISSUER"]
                errors.append(("config", container, "env", without_flag + [dict(name="CP_RUNNER_ISSUER", value="0")]))
                override = dict(name="CP_SCALER_READ_TOKEN", value=SENTINEL)
                errors.append(("role", container, "env", container["env"] + [override]))
                for volume in spec["volumes"][2:]:
                    errors.append(("tls", volume["secret"], "defaultMode", 0o444))
                    for item in volume["secret"]["items"]:
                        errors.append(("tls", item, "path", SENTINEL))
                for mount in container["volumeMounts"]:
                    errors.append(("mount", mount, "readOnly", False))
                for key, item, field, wrong in errors:
                    root = deepcopy(base)
                    saved, item[field] = item[field], wrong
                    scaler_projection(root["scalers"][i]["rows"], spec, issuer)
                    item[field] = saved
                    records = self.check(root, 1)
                    self.find(records, f"S{i+1}.{key}", "MISMATCH")
                    self.find(records, f"S{2-i}.{key}", "MATCH")
                root = deepcopy(base)
                row(root["scalers"][i]["rows"], "role")["valid"] = None
                records = self.check(root, 1)
                self.find(records, f"S{i+1}.role", "UNVERIFIED")
                self.find(records, f"S{2-i}.role", "MATCH")
                self.find(records, f"S{i+1}.identity", "MATCH")
            for key, field in [("config", "same"), ("mount", "present"), ("tls", "valid"), ("role", "valid"),
                               ("primary", "valid"), ("ports", "same"), ("loaded", "same"), ("observe", "valid")]:
                root = deepcopy(base)
                item = row(root["scalers"][1]["rows"], key)
                for value, reason in [(False, "MISMATCH"), (None, "UNVERIFIED")]:
                    item[field] = value
                    bad = self.find(self.check(root, 1), f"S2.{key}", reason)
                    self.assertEqual((bad["ac"], bad["key"], bad["index"]), ("AC4", None, None))
                item["issuer"] = True
                self.check(root, 2)
            for key, ac in [("identity", 10), ("certificate", 10), ("keyPair", 10), ("permissions", 10),
                            ("boot", 11), ("disk", 12), ("registration", 12)]:
                root = deepcopy(base)
                item = row(root["runners"], key, "M2")
                for field in ("present", "valid", "same"):
                    for value, reason in [(False, "MISMATCH"), (None, "UNVERIFIED")]:
                        item[field] = value
                        records = self.check(root, 1)
                        self.assertEqual(self.find(records, f"M2.{key}", reason)["ac"], f"AC{ac}")
                        self.find(records, f"M1.{key}", "MATCH")
                    item[field] = True

    def test_api_non_secret_sources_and_tls_projection_are_independent_of_the_nine_keys(self):
        base = request()
        spec = pod("api")
        container = spec["containers"][0]
        env = {item["name"]: item for item in container["env"]}
        cluster = stacks()["gke"]
        references = dict(CP_ENV="ultra", CP_REGION=cluster["region"], CP_GCP_PROJECT=cluster["project"],
                          CP_NATIVE_DISPATCH_PORT="50052", CP_VALKEY_URL="redis://envoy.ultra.svc:6379",
                          OTEL_EXPORTER_OTLP_ENDPOINT="http://otel-collector.ultra.svc:4318")
        expected = {key: dict(name=key, value=value) for key, value in references.items()}
        expected["POD_UID"] = dict(name="POD_UID", valueFrom=dict(fieldRef=dict(fieldPath="metadata.uid")))

        def check(key, same, code):
            item = row(base["api"]["rows"], key)
            item["same"] = same
            records = self.check(base, code)
            self.find(records, "P1", "MATCH")
            self.find(records, f"P1.{key}", "MISMATCH" if code else "MATCH")
            item["same"] = True

        for name, source in expected.items():
            check("config", env[name] == source, 0)
            check("config", dict(env[name], value=SENTINEL) == source, 1)
        tls = spec["volumes"][0]["secret"]
        files = ("tls.crt", "tls.key", "rpc.crt", "rpc.key", "rpc-ca.crt")

        def projected(volume):
            return (volume["defaultMode"] == 0o440 and len(volume["items"]) == len(files)
                    and {i["key"]: i["path"] for i in volume["items"]} == {f: f for f in files})

        check("tls", projected(tls), 0)
        check("tls", projected(dict(tls, defaultMode=0o444)), 1)
        for i in range(len(files)):
            changed = deepcopy(tls)
            changed["items"][i]["path"] = SENTINEL
            check("tls", projected(changed), 1)
            changed["items"].pop(i)
            check("tls", projected(changed), 1)
        base["api"]["bindings"][1] = binding("P1", dict(container, envFrom=[]))
        self.find(self.check(base, 1), "P1", "API_ENVFROM_FORBIDDEN")
        base["api"]["bindings"][1] = binding("P1", container)
        for supplied, reason in [(None, "UNVERIFIED"), (False, "MISMATCH")]:
            row(base["api"]["rows"], "config")["present"] = supplied
            records = self.check(base, 1)
            self.find(records, "template", "MATCH")
            self.find(records, "P1", "MATCH")
            self.find(records, "P1.config", reason)

    def test_configuration_and_organization_grants_are_independent(self):
        base = request("trial", machines=["M1"])
        rows = self.check(base, 0)
        self.assertEqual(sum(r["reason"] == "MATCH" and r["ac"] == "AC13" for r in rows), 32)
        for field in ("grant", "receipt", "physical", "total", "stable"):
            for value, reason in [(False, "MISMATCH"), (None, "UNVERIFIED")]:
                root = deepcopy(base)
                root["queues"][29][field] = value
                result = self.check(root, 1)
                self.find(result, "Q2.13", reason)
                self.find(result, "Q1.13", "MATCH")
                self.find(result, "S2.loaded", "SLICES_MATCH")
        for count in (1, 16):
            self.find(self.check(dict(base, queues=base["queues"][:-count]), 1), "Q2.15", "UNVERIFIED")
        root = deepcopy(base)
        root["queues"][0]["version"] = "V2"
        records = self.check(root, 1)
        self.find(records, "Q1.00", "MISMATCH")
        self.find(records, "Q1.00", "UNVERIFIED")
        for index in (0, len(base["queues"])):
            mixed = deepcopy(base)
            mixed["queues"].insert(index, root["queues"][0])
            for receipt, expected in [(True, ["MISMATCH"]), (False, ["MISMATCH"]),
                                      (None, ["MISMATCH", "UNVERIFIED"])]:
                approved = next(q for q in mixed["queues"] if q["version"] == "V1" and q["shard"] == "00")
                approved["receipt"] = receipt
                records = self.check(mixed, 1)
                self.assertEqual([r["reason"] for r in records if r["object"] == "Q1.00"], expected)
                self.find(records, "Q1.01", "MATCH")
                self.find(records, "Q2.00", "MATCH")
        root["queues"][0]["shard"] = "16"
        self.check(root, 2)
        self.check(dict(base, queues=base["queues"] * 2), 2)
        root = deepcopy(base)
        root["expected"]["orgs"][1]["object"] = "Q1"
        self.check(root, 2)
        base["scalers"][0]["loaded"]["slices"] = ["07"]
        self.find(self.check(base, 1), "Q2.15", "MATCH")

    def test_organization_totals_cannot_mask_wrong_shards_or_physical_counts(self):
        base = request("trial", machines=["M1"])
        one = [1, 0] + [0]*14
        swapped = [0, 1] + [0]*14
        waiting = [("W1",)] + [()]*15

        def reconcile(code, *, approved=one, receipts=one, granted=one, counts=one, indexes=waiting,
                      limit=1, end_version="V1"):
            queues = list(queue_projection("Q1", "V1", approved, receipts, granted, counts, indexes,
                                           limit, end_version))
            result = self.check(dict(base, queues=queues + base["queues"][16:]), code)
            self.find(result, "Q2.00", "MATCH")
            self.find(result, "S2.loaded", "SLICES_MATCH")
            return {r["object"] for r in result if r["ac"] == "AC13" and r["reason"] == "MISMATCH"}

        reconcile(0)
        reconcile(0, limit=2)
        reconcile(0, approved=[0]*16, receipts=[0]*16, granted=[0]*16, counts=[0]*16, indexes=[()]*16, limit=0)
        for source in ("approved", "receipts", "granted"):
            self.assertEqual(reconcile(1, **{source: swapped}), {"Q1.00", "Q1.01"})
        self.assertEqual(reconcile(1, indexes=[()]*16), {"Q1.00"})
        self.assertEqual(reconcile(1, counts=[0]*16), {"Q1.00"})
        self.assertEqual(reconcile(1, counts=swapped, indexes=[(), ("W1",)] + [()]*14), {"Q1.01"})
        all_shards = {f"Q1.{s}" for s in SHARDS}
        self.assertEqual(reconcile(1, limit=0), all_shards)
        self.assertEqual(reconcile(1, end_version="V2"), all_shards)
        for value in (-1, 0.5, "01", 2**53):
            invalid = [value] + [0]*15
            self.assertEqual(reconcile(1, approved=invalid, receipts=invalid, granted=invalid), all_shards)
        for extra, code in [(0, 0), (1, 1)]:
            amounts = [2**53-1, extra] + [0]*14
            reconcile(code, approved=amounts, receipts=amounts, granted=amounts, limit=2**53-1)

    def test_all_eight_lists_are_compared_separately(self):
        root = request()
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        only_seven = regions.compile_pool("ultra", deploy, stacks(), 1)["slices"]
        self.assertEqual(only_seven, ["07"])
        positions = [("Pool", key, root["pool"][key]) for key in ("approved", "compiled", "immutable", "active")]
        positions += [(s["object"], key, s[key]) for s in root["scalers"] for key in ("mounted", "loaded")]
        self.check(root, 0)
        for obj, link, item in positions:
            source = item.pop("source")
            self.check(root, 2)
            item["source"] = source
            evidence = proof(root, obj, link)
            for mapped in (None, False):
                evidence["mapped"] = mapped
                records = self.check(root, 1)
                self.assertEqual(sum(r["reason"] == "SLICES_MATCH" for r in records), 7)
                unknown = self.find(records, f"{obj}.{link}", "SLICES_UNKNOWN")
                self.assertEqual([unknown[k] for k in DIFF], [None]*4)
                if mapped is False:
                    self.find(records, f"{obj}.{link}", "MISMATCH")
            evidence["mapped"] = True
            item["slices"] = only_seven
            records = self.check(root, 1)
            self.assertEqual(sum(r["reason"] == "SLICES_MATCH" for r in records), 7)
            bad = self.find(records, f"{obj}.{link}", "SLICES_INCOMPLETE")
            self.assertEqual(bad["sources"], [link])
            self.assertEqual([bad[k] for k in DIFF], [SHARDS[:7] + SHARDS[8:], [], [], []])
            item["coverage"] = "partial"
            for values in [only_seven, SHARDS]:
                item["slices"] = values
                self.find(self.check(root, 1), f"{obj}.{link}", "SLICES_PARTIAL")
            item["coverage"] = "complete"
        for _, _, item in positions:
            item["slices"] = only_seven
        self.assertEqual(sum(r["reason"] == "SLICES_INCOMPLETE" for r in self.check(root, 1)), 8)
        root = request()
        first, second = root["scalers"]
        first["loaded"]["slices"].remove("00")
        second["loaded"]["slices"].remove("15")
        result = self.check(root, 1)
        for obj, shard in [("S1", "00"), ("S2", "15")]:
            self.assertEqual(self.find(result, obj + ".loaded", "SLICES_INCOMPLETE")["missingSlices"], [shard])
        proof(root, "S2", "loaded")["until"] = root["asOf"]
        self.find(self.check(root, 1), "S2.loaded", "SLICES_UNKNOWN")
        root["scalers"].pop()
        result = self.check(root, 1)
        for link in ("mounted", "loaded"):
            self.find(result, "S2." + link, "SLICES_UNKNOWN")

        root = request()
        root["expected"]["scalers"][1] = "S3"
        result = self.check(root, 1)
        self.find(result, "scalers", "MISMATCH")
        self.assertFalse(any(r["object"].startswith("S2.") for r in result))
        for link in ("mounted", "loaded"):
            self.find(result, "S1." + link, "SLICES_MATCH")
            self.find(result, "S3." + link, "SLICES_UNKNOWN")

    def test_same_version_conflict_is_independent_of_slice_coverage(self):
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        deploy["autoscaler"]["pools"]["next"]["slices"] = SHARDS.copy()
        approved = regions.compile_pool("ultra", deploy, stacks(), 1)
        for i in (0, 1):
            root = request()
            replica = root["scalers"][i]
            changed = deepcopy(approved)
            changed["slices"].reverse()
            replica["loaded"]["slices"] = changed["slices"]
            row(replica["rows"], "loaded")["same"] = regions.canonical(changed) == regions.canonical(approved)
            records = self.check(root, 1)
            self.assertEqual(sum(r["reason"] == "SLICES_MATCH" for r in records), 8)
            self.find(records, f"S{i+1}.loaded", "MISMATCH")
            self.find(records, f"S{2-i}.loaded", "MATCH")

    def test_slice_shapes_and_exact_differences(self):
        base = request()
        for obj, key in [(base["pool"], "active"), (base["scalers"][1], "loaded")]:
            saved = obj.pop(key)
            self.check(base, 2)
            obj[key] = saved
        for obj, keys in [(base["pool"], ("approved", "compiled", "immutable", "active")),
                          *((s, ("mounted", "loaded")) for s in base["scalers"])]:
            for key in keys:
                obj[key]["slices"].reverse()
        self.check(base, 0)
        item = base["scalers"][1]["loaded"]
        item["slices"] = SHARDS + ["16"]
        records = self.check(base, 1)
        extra = self.find(records, "S2.loaded", "SLICES_EXTRA")
        self.assertEqual([extra[k] for k in DIFF], [[], ["16"], [], []])
        self.assertEqual([r for r in records if r["ac"] == "AC14" and r["object"] == "S2.loaded"], [extra])
        item["slices"] = []
        self.assertEqual(self.find(self.check(base, 1), "S2.loaded", "SLICES_INCOMPLETE")["missingSlices"], SHARDS)
        item["slices"] = SHARDS.copy()
        item["slices"][13] = "07"
        records = self.check(base, 1)
        self.find(records, "S2.loaded", "SLICES_DUPLICATE")
        self.find(records, "S2.loaded", "SLICES_INCOMPLETE")
        item["slices"].extend(["16", "7", "0b", "", " 7", "０７", "07\n", "007", SENTINEL, "é"*64])
        records = self.check(base, 1)
        for reason in ("INCOMPLETE", "DUPLICATE", "INVALID", "EXTRA"):
            bad = self.find(records, "S2.loaded", "SLICES_" + reason)
            self.assertEqual([bad[k] for k in DIFF], [["13"], ["16"], ["07"], list(range(17, 26))])
        for invalid in ["07", {}, [1], [False], [None], [{}], [[]], ["é"*64 + "x"],
                        ["00", 1, "02"], SHARDS + [False], ["07", None]]:
            item["slices"] = invalid
            self.check(base, 2)
        item["coverage"] = "unknown"
        self.check(base, 2)
        del item["slices"]
        self.find(self.check(base, 1), "S2.loaded", "SLICES_UNKNOWN")
        for level in ("complete", "partial"):
            item["coverage"] = level
            self.check(base, 2)
        item.update(coverage="invalid", slices=SHARDS)
        self.check(base, 2)
