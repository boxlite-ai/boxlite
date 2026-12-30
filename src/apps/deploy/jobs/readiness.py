"""Compare one phase of redacted evidence. Nothing here authorizes live operations."""
from collections import Counter
from graphlib import TopologicalSorter
from itertools import chain
import json
import os
import re
import sys

from infra import run
from jobs import readiness_input as schema
from kubernetes.manifests import API_SETTINGS

OWNERS = {
    1: "平台", 2: "平台", 3: "运维", 4: "API 与平台", 5: "账号与 API", 6: "账号与 API",
    7: "账号与 API", 8: "API 与权益方", 9: "API 与权益方", 10: "平台证书方", 11: "Runner 与平台",
    12: "API 与 Runner", 13: "控制面", 14: "Autoscaler", 15: "API 与 Autoscaler", 16: "API",
    17: "账号、API、Runner 与权益方", 18: "运维与业务审批人",
}
LIST_OWNERS = {"approved": "控制面", "compiled": "控制面", "immutable": "发布与平台",
               "active": "发布与平台", "mounted": "平台", "loaded": "Autoscaler"}
DIFF_FIELDS = ("missingSlices", "extraSlices", "duplicateSlices", "invalidIndexes")
PASS = {"INPUT_VALID", "SCOPE_MATCH", "MATCH", "SLICES_MATCH"}
PENDING = {"UNVERIFIED", "API_BINDINGS_UNKNOWN", "API_BINDINGS_PARTIAL", "SLICES_UNKNOWN", "SLICES_PARTIAL"}


def row_ac(group, key):
    if group == "pool":
        return 14 if key in ("source", "compiled", "immutable", "active", "projection", "slices") else 3
    if group == "runners":
        if key in ("identity", "certificate", "keyPair", "permissions"):
            return 10
        return 11 if key in ("host", "boot") else 12
    if group == "api":
        return {"primary": 5, "entitlement": 8, "directory": 14, "loaded": 14}.get(key, 4)
    return 4


def outcome(reason):
    if reason in PASS:
        return "已通过", "留存"
    if reason in ("OUT_OF_SCOPE", "NOT_DUE"):
        return "需真实环境核实", "另行核实"
    if reason in PENDING:
        return "需真实环境核实", "补齐该对象证明" if reason.startswith("API_") else "补证"
    return "缺少供应", "核对来源映射" if reason.startswith("API_") else "核对供应"


def sort_key(row):
    return (int(row["ac"][2:]), row["object"], row["layer"], row["reason"], row["sources"],
            row.get("key") or "", -1 if row.get("index") is None else row["index"], row["owner"], row["next"])


class Report:
    def __init__(self, root):
        self.observed, self.proofs, self.groups = schema.validate(root)
        self.root = root
        self.batch = root["batch"]
        self.phase = root["phase"]
        scope = root["scope"]
        self.authority = [scope["source"]] if any(
            (self.batch, self.phase, module, scope["source"]) in self.proofs
            for module in scope["modules"]
        ) else []
        self.unused = set(self.proofs)
        self.rows = []
        self.code = 0

    def emit(self, ac, obj, reason, sources=(), *, owner=None, key=None, index=None,
             diff=None, action=None, layer="离线"):
        status, default = outcome(reason)
        if layer == "离线" and reason not in PASS:
            self.code = 1
        row = dict(batch=self.batch, phase=self.phase, ac=f"AC{ac}", object=obj, layer=layer,
                   owner=owner or OWNERS[ac], status=status, reason=reason,
                   sources=sorted(set(sources)), next=action or default)
        if ac == 4:
            row.update(key=key, index=index)
        if ac == 14:
            row.update(diff or dict.fromkeys(DIFF_FIELDS))
        self.rows.append(row)

    def register(self, obj, *sources):
        for source in sources:
            self.unused.discard((self.batch, self.phase, obj, source))

    def evidence(self, obj, *sources):
        registered, checks = [], []
        for source in sources:
            ref = self.batch, self.phase, obj, source
            proof = self.proofs.get(ref)
            if proof is None:
                checks.append(None)
                continue
            registered.append(source)
            checks.append(proof["mapped"])
            if not proof["at"] <= self.root["asOf"] < proof["until"]:
                checks.append(None)
        if len(set(sources)) != len(sources):
            checks.append(False)
        return registered, checks

    def compare(self, ac, obj, sources, checks, success="MATCH", owner=None):
        if False in checks:
            self.emit(ac, obj, "MISMATCH", sources, owner=owner)
        if None in checks:
            self.emit(ac, obj, "UNVERIFIED", sources, owner=owner)
        if all(checks):
            self.emit(ac, obj, success, sources, owner=owner)
        return all(checks)

    def scope(self):
        scope = self.root["scope"]
        selected = set(scope["modules"])
        try:
            declared = set(run.discover(selected=selected))
        except ValueError:
            declared = set()
        if any(("ultra", module) not in declared for module in selected):
            self.emit(2, "scope", "UNVERIFIED")
        if self.observed.keys() - selected:
            self.emit(2, "scope", "MISMATCH")
        verified = set()
        for module in TopologicalSorter(run.DEPENDENCIES).static_order():
            if module not in selected:
                if self.phase == "scope":
                    self.emit(2, module, "OUT_OF_SCOPE", self.authority, layer="实地")
                else:
                    self.emit(2, module, "MISMATCH")
                continue
            item = self.observed.get(module)
            refs = [scope["source"]]
            upstream = set(run.DEPENDENCIES[module])
            checks = [("ultra", module) in declared, upstream <= selected]
            if not upstream <= verified:
                checks.append(None)
            if item is None:
                checks.append(None)
            else:
                refs.append(item["source"])
                checks.extend([item["project"] == scope["project"], item["region"] == scope["region"],
                               set(item["upstream"]) == upstream])
            self.register(module, *refs)
            sources, mapped = self.evidence(module, *refs)
            if self.compare(2, module, sources, checks + mapped, "SCOPE_MATCH"):
                verified.add(module)

    def submitted_rows(self):
        yield from self.root["pool"]["rows"]
        yield from self.root["api"]["rows"]
        for item in self.root["scalers"]:
            yield from item["rows"]
        yield from self.root.get("runners", ())

    def inventory(self):
        expected = self.root["expected"]
        self.register(expected["pool"], expected["source"])
        sources, checks = self.evidence(expected["pool"], expected["source"])
        # The proof key has no role field. The inventory needs its own proof
        # before any of the pool rows or slice lists can be evaluated.
        pool = self.root["pool"]
        source = expected["source"]
        checks.extend([all(source not in (row["approved"], row["observed"])
                           for row in self.submitted_rows() if row["object"] == expected["pool"]),
                       all(source != pool[link]["source"] for link in schema.POOL_LISTS),
                       expected["batch"] == self.batch, expected["phase"] == self.phase,
                       bool(expected["api"]), len(expected["scalers"]) == 2])
        if self.phase in ("bootstrap", "bound"):
            checks.append(not expected["runners"])
        if self.phase == "trial":
            checks.extend([bool(expected["runners"]), bool(expected["orgs"])])
        else:
            checks.append(not expected["orgs"])
        return self.compare(1, "expected", sources, checks)

    def register_objects(self):
        # An authorized row cites its own sources even under the wrong replica
        # or version. Only the subsequent comparisons can establish a match.
        expected = self.root["expected"]
        allowed = {"template", expected["pool"], *expected["api"], *expected["scalers"], *expected["runners"]}
        allowed.update(grant["object"] for grant in expected["orgs"])
        for row in chain(self.submitted_rows(), self.root.get("queues", ())):
            if row["object"] in allowed:
                self.register(row["object"], row["approved"], row["observed"])
        for item in self.root["api"]["bindings"]:
            if item["object"] in allowed:
                self.register(item["object"], item["source"])
        for link in schema.POOL_LISTS:
            self.register(expected["pool"], self.root["pool"][link]["source"])
        for item in self.root["scalers"]:
            if item["object"] in expected["scalers"]:
                for link in schema.SCALER_LISTS:
                    self.register(item["object"], item[link]["source"])

    def compare_rows(self, group, values, objects, keys):
        owner = "Autoscaler 与平台" if group == "scalers" else None
        allowed = set(objects)
        if any(obj not in allowed for obj, _ in values):
            self.emit(row_ac(group, keys[0]), group, "MISMATCH", owner=owner)
        for obj in objects:
            for key in keys:
                ac = row_ac(group, key)
                row = values.get((obj, key))
                target = f"{obj}.{key}"
                if row is None:
                    self.emit(ac, target, "UNVERIFIED", owner=owner)
                    continue
                sources, checks = self.evidence(obj, row["approved"], row["observed"])
                checks.extend(row[field] for field in schema.ROW_CHECKS)
                self.compare(ac, target, sources, checks, owner=owner)

    def binding(self, obj):
        item = self.groups["bindings"].get(obj)
        sources, checks = self.evidence(obj, item["source"]) if item else ([], [None])
        if False in checks:
            self.emit(4, obj, "MISMATCH", sources)
        if not all(checks) or item["coverage"] == "unknown":
            self.emit(4, obj, "API_BINDINGS_UNKNOWN", sources)
            return
        start = len(self.rows)
        if item.get("hasEnvFrom"):
            self.emit(4, obj, "API_ENVFROM_FORBIDDEN", sources)
        seen = set()
        for i, entry in enumerate(item["entries"]):
            name = entry["name"]
            key = name if name in API_SETTINGS else None
            if key in seen:
                self.emit(4, obj, "API_BINDING_DUPLICATE", sources, key=key, index=i)
            if key:
                seen.add(key)
            if (not key or entry["kind"] != "secretKeyRef" or entry["secret"] != "ultra-api"
                    or entry["key"] != name or not entry["required"]):
                self.emit(4, obj, "API_BINDING_MISMATCH", sources, key=key, index=i)
        if item["coverage"] == "partial":
            self.emit(4, obj, "API_BINDINGS_PARTIAL", sources)
        else:
            for key in set(API_SETTINGS) - seen:
                self.emit(4, obj, "API_BINDING_MISSING", sources, key=key)
        if len(self.rows) == start:
            self.emit(4, obj, "MATCH", sources)

    def slices(self, obj, link, item):
        target, owner = f"{obj}.{link}", LIST_OWNERS[link]
        sources, checks = self.evidence(obj, item["source"]) if item else ([], [None])
        if False in checks:
            self.emit(14, target, "MISMATCH", sources, owner=owner)
        level = item["coverage"] if all(checks) else "unknown"
        if level != "complete":
            action = "补齐该副本的完整加载证据" if link == "loaded" else "补齐该对象证明"
            self.emit(14, target, "SLICES_" + level.upper(), sources, owner=owner, action=action)
            return
        counts, invalid = Counter(), []
        for i, value in enumerate(item["slices"]):
            if re.fullmatch("[0-9]{2}", value):
                counts[value] += 1
            else:
                invalid.append(i)
        diff = dict(missingSlices=sorted(schema.SHARDS - counts.keys()),
                    extraSlices=sorted(counts.keys() - schema.SHARDS),
                    duplicateSlices=sorted(k for k, count in counts.items() if count > 1),
                    invalidIndexes=invalid)
        reasons = ("SLICES_INCOMPLETE", "SLICES_EXTRA", "SLICES_DUPLICATE", "SLICES_INVALID")
        for reason, differences in zip(reasons, diff.values(), strict=True):
            if differences:
                action = "核对该副本的生效配置" if link == "loaded" else "核对该配置"
                self.emit(14, target, reason, sources, owner=owner, diff=diff, action=action)
        if not any(diff.values()):
            self.emit(14, target, "SLICES_MATCH", sources, owner=owner, diff=diff)

    def queues(self, grants):
        queues = self.groups["queues"]
        versions = {g["object"]: g["version"] for g in grants}
        if any(obj not in versions for obj, _, _ in queues):
            self.emit(13, "queues", "MISMATCH")
        wrong = {(obj, shard) for obj, version, shard in queues if versions.get(obj) != version}
        for obj, version in versions.items():
            for shard in schema.SHARDS:
                target = f"{obj}.{shard}"
                row = queues.get((obj, version, shard))
                if row is None:
                    sources, checks = [], [None]
                else:
                    sources, checks = self.evidence(obj, row["approved"], row["observed"])
                    checks.extend(row[field] for field in schema.QUEUE_CHECKS)
                checks.append((obj, shard) not in wrong)
                self.compare(13, target, sources, checks)

    def objects(self):
        expected = self.root["expected"]
        self.compare_rows("pool", self.groups["pool"], [expected["pool"]], self.groups["pool_keys"])
        for link in schema.POOL_LISTS:
            self.slices(expected["pool"], link, self.root["pool"][link])
        self.compare_rows("api", self.groups["api"], expected["api"], schema.API)
        bindings = {"template", *expected["api"]}
        if self.groups["bindings"].keys() - bindings:
            self.emit(4, "bindings", "MISMATCH")
        for obj in bindings:
            self.binding(obj)
        if self.groups["scalers"].keys() - set(expected["scalers"]):
            self.emit(4, "scalers", "MISMATCH", owner="Autoscaler 与平台")
        actual = {item["object"]: item for item in self.root["scalers"]}
        for obj in expected["scalers"]:
            self.compare_rows("scalers", self.groups["scalers"].get(obj, {}), [obj], schema.SCALER)
            for link in schema.SCALER_LISTS:
                self.slices(obj, link, actual.get(obj, {}).get(link))
        if "runners" in self.root:
            self.compare_rows("runners", self.groups["runners"], expected["runners"], schema.RUNNER)
        if "queues" in self.root:
            self.queues(expected["orgs"])

    def evaluate(self):
        self.scope()
        scope_sources = {source for row in self.rows for source in row["sources"]}
        # A failed inventory binding makes downstream references unknowable.
        bound = False
        if self.phase != "scope":
            if self.code:
                self.emit(1, "expected", "UNVERIFIED")
            else:
                bound = self.inventory()
                if bound:
                    self.register_objects()
                    self.objects()
        if self.unused and (self.phase == "scope" or bound):
            self.emit(1, "evidence", "MISMATCH")
        current = all(p["at"] <= self.root["asOf"] < p["until"] for p in self.proofs.values())
        self.emit(1, "scope", "INPUT_VALID" if current else "UNVERIFIED", scope_sources)
        # Field verification has its own evidence. It never grants or revokes
        # the offline result, even when every observation matches.
        due = {3, 4, 5, 14} if self.phase != "scope" else set()
        if bound and self.root["expected"]["runners"]:
            due.update((10, 11, 12))
        if self.phase == "trial":
            due.update(range(3, 19))
        for ac in range(3, 19):
            self.emit(ac, self.phase, "UNVERIFIED" if ac in due else "NOT_DUE", self.authority, layer="实地")
        self.rows.sort(key=sort_key)
        self.rows.append(dict(batch=self.batch, complete=True, rows=len(self.rows), code=self.code))
        return self.rows, self.code


def main(stream, output):
    try:
        rows, code = Report(schema.decode(stream)).evaluate()
    except (ValueError, KeyError, TypeError, IndexError, OSError, OverflowError):
        rows = [dict(batch=None, phase=None, ac="AC1", object="input", layer="离线", owner="平台",
                     status="无效", reason="INPUT_INVALID", sources=[], next="重建输入")]
        code = 2
    try:
        for row in rows:
            line = json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n"
            pending = memoryview(line.encode("utf-8"))
            while pending:
                written = output.write(pending)
                if type(written) is not int or not 0 < written <= len(pending):
                    return 2
                pending = pending[written:]
        output.flush()
    except Exception:
        # A caller-supplied stream may raise its own exception after accepting bytes.
        # Never write a diagnostic or completion record to a failed stream.
        return 2
    return code


def cli():
    # Leave no buffered report bytes for a second flush during interpreter shutdown.
    try:
        with os.fdopen(sys.stdout.fileno(), "wb", buffering=0, closefd=False) as output:
            return main(sys.stdin.buffer, output)
    except Exception:
        return 2


if __name__ == "__main__":
    sys.exit(cli())
