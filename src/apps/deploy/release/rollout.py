"""Recoverable, in-place Runner rollout. All external operations are injected."""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from release.discovery import Blocked, check_version, exact_selection, name, require
from release.osconfig import assignment_id, policy
from release.runner_clients import Clients


def artifact(path, digest, env=None):
    from release.candidate import parse, check_channel
    raw = Path(path).read_bytes()
    manifest = parse(raw, json.loads(raw)["tag"], digest)
    check_channel(manifest, env, os.getenv("CP_RELEASE_BUCKET", ""))
    return rollout_target(manifest, digest)


def rollout_target(manifest, digest):
    """Pair the verified raw manifest digest with the next-pool Runner only."""
    return dict(tag=manifest["tag"], sha256=digest, runner=manifest["runner_next"])


def check_native_pair(previous, candidate):
    """The online archive replaces only the executable. A changed host needs a new VM."""
    if "native_sha256" in previous or "native_sha256" in candidate:
        require(previous.get("program_source") == candidate.get("program_source"),
                "Runner boot mode changed")
        pin = previous.get("native_sha256")
        require(isinstance(pin, str) and re.fullmatch("[0-9a-f]{64}", pin)
                and candidate.get("native_sha256") == pin, "Incompatible native runtime or journal")


def check_native_hosts(hosts, runner):
    require(all(host.get("native_sha256") == runner.get("native_sha256") for host in hosts.values()),
            "Runner host and release runtime mismatch")


def rollout_options(data, env):
    require(isinstance(data, dict), "Invalid rollout settings")
    if "stages" not in data:
        return data
    stage = data["stages"].get(env)
    require(isinstance(stage, dict), "Missing target environment")
    deploy = stage.get("deploy", {})
    require(isinstance(deploy, dict), "Invalid deploy settings")
    return deploy.get("runnerRollout", {})


def mock_pair(env, previous, candidate):
    from release.candidate import MOCK_BUCKET
    bucket = os.getenv("CP_RELEASE_BUCKET", "")
    return (env == "ultra" and bool(re.fullmatch(MOCK_BUCKET, bucket))
            and all(item["tag"].startswith("mock-") and item["runner"].get("package_uri", "").startswith(
                f"gs://{bucket}/releases/{item['tag']}/") for item in (previous, candidate)))


class RehearsalInterrupted(RuntimeError):
    """Keep the original release lock and pause after verified policy removal."""


def validate_interruption(req, target):
    """Reject any other rollout before the engine records a write intent."""
    from infra import isolation, rehearsal
    hosts = target.get("hosts")
    if (not isolation.personal() or not rehearsal.enabled.get() or req["environment"] != "ultra"
            or req["component"] != "runner" or req["action"] != "deploy"
            or not req["tag"].startswith("mock-") or not req["options"]["previous_tag"].startswith("mock-")
            or target["binary_digest"] == target["previous_digest"]
            or not isinstance(hosts, dict) or len(hosts) != 1):
        raise ValueError("interruption requires a single-host Mac ultra mock deployment")
    (key, host), = hosts.items()
    labels = host["labels"]
    if (key != host["id"] or host.get("channel") != "mock" or host["status"] != "RUNNING"
            or host["project"] != isolation.PROJECT or len(host["disk_ids"]) != 2
            or len(set(host["disk_ids"])) != 2 or labels != {
                "boxlite-host": key, "boxlite-stage": "ultra", "boxlite-role": "runner",
                "boxlite-pool": "next", "boxlite-plan": host["plan"]}):
        raise ValueError("unverified interruption target")


def options(custom, *, mock=False):
    require(isinstance(custom, dict), "Invalid runnerRollout settings")
    cfg = dict(canaryInstances=1, canaryWaitSeconds=300, zoneConcurrencyPercent=10, minWaitSeconds=30)
    require(custom.keys() <= cfg.keys(), "Unknown runnerRollout option")
    cfg.update(custom)
    first, later = (60, 15) if mock else (300, 30)
    require(all(type(v) is int for v in cfg.values()) and cfg["canaryInstances"] == 1
            and 1 <= cfg["zoneConcurrencyPercent"] <= 100 and first <= cfg["canaryWaitSeconds"] < 900
            and later <= cfg["minWaitSeconds"] < 900, "Invalid Runner rollout limits")
    return cfg


def batches(hosts, cfg):
    pending = sorted(hosts, key=lambda vm: (vm["zone"], int(vm["id"])))
    if pending:
        yield [pending.pop(0)["id"]], cfg["canaryWaitSeconds"]
    zones = {}
    for vm in pending:
        zones.setdefault(vm["zone"], []).append(vm["id"])
    for ids in zones.values():
        width = max(1, len(ids) * cfg["zoneConcurrencyPercent"] // 100)
        for start in range(0, len(ids), width):
            yield ids[start:start + width], cfg["minWaitSeconds"]


def write_record(path, record):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as file:
        json.dump(record, file, sort_keys=True)
        file.flush()
        os.fsync(file.fileno())
    os.replace(file.name, path)
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def pointer(status):
    return dict(tag=status["stable_candidate_tag"], sha256=status["stable_manifest_sha256"])


def pair(target):
    return dict(tag=target["tag"], sha256=target["sha256"])


class Rollout:
    def __init__(self, clients, path, previous, candidate, cfg, clock=time):
        self.c, self.clock, self.path = clients, clock, Path(path)
        require(pair(previous) != pair(candidate), "Already stable")
        check_native_pair(previous["runner"], candidate["runner"])
        if "native_sha256" in candidate["runner"]:
            require(not any(t["tag"].startswith("mock-") for t in (previous, candidate)),
                    "Mock artifacts cannot upgrade native hosts")
        self.old, self.new = previous, candidate
        self.release = clients.release_id
        mock = mock_pair(clients.env, previous, candidate)
        identity = dict(release_id=self.release, env=clients.env, project=clients.project,
                        region=clients.region, previous=previous, candidate=candidate)
        if self.path.exists():
            self.state = json.loads(self.path.read_bytes())
            require(self.state["identity"] == identity, "Release id, environment or artifacts changed")
        else:
            self.state = dict(identity=identity, config=options(cfg, mock=mock), commands=[], batches=[],
                              actions_run_id=os.getenv("GITHUB_RUN_ID"))
        self.cfg = options(self.state["config"], mock=mock)

    def save(self):
        write_record(self.path, self.state)

    def status(self):
        s = self.c.scaler("status")
        require(s["env"] == self.c.env and s["region"] == self.c.region
                and s["pool_id"] == f"{self.c.env}-{self.c.region}-next", "Wrong pool")
        return s

    def command(self, action, **fields):
        # Persist the command before the CLI can send it. Recovery only
        # looks up this ID until the original operation is accounted for.
        cmd = dict(action=action, request_id=str(uuid.uuid4()), release_id=self.release,
                   reason="Runner release", **fields)
        self.state["commands"].append(cmd)
        self.save()
        try:
            reply = self.c.scaler(**cmd)
        except (subprocess.SubprocessError, TimeoutError, OSError):
            reply = self.c.scaler("status", request_id=cmd["request_id"])
        self.receipt(cmd, reply)

    def receipt(self, cmd, reply):
        require(reply["request_id"] == cmd["request_id"] and reply["action"] == cmd["action"]
                and reply["release_id"] == self.release
                and reply["status"] in (["completed", "in_progress"] if cmd["action"] == "pause"
                                        else ["completed"]), "Unknown scaler operation")
        cmd["receipt"] = reply
        self.save()

    def reconcile(self):
        for cmd in self.state["commands"]:
            if "receipt" not in cmd:
                self.receipt(cmd, self.c.scaler("status", request_id=cmd["request_id"]))

    def pause(self):
        self.reconcile()
        s = self.status()
        if s["pause_state"] == "active":
            require("mode" not in self.state, "Existing release lost its pause")
            require(pointer(s) == pair(self.old) and s["verified"] and s["instances"] > 0,
                    "Need a verified non-empty pool at the expected stable version")
            if "native_sha256" in self.old["runner"]:
                require(len(self.fixed()) == s["instances"], "Incomplete native host inventory")
            self.capacity()
            self.state.update(mode=s["mode"], config_version=s["config_version"], before=pointer(s))
            self.command("pause", ttl="15m", expected_revision=s["revision"])
        else:
            require(s["release_id"] == self.release and "mode" in self.state, "Foreign or untracked pause")
            self.command("renew", ttl="15m")
        deadline = self.clock.time() + 900
        while True:
            s = self.status()
            require(s["release_id"] == self.release and not s["renewal_expired"], "Lost pause")
            if s["pause_state"] == "paused" and not s["unresolved"] and s["inflight"] == 0:
                self.state["paused_revision"] = s["revision"]
                self.save()
                return
            require(self.clock.time() < deadline, "Timeout waiting for pause")
            self.clock.sleep(5)

    def check_pause(self, s):
        require(s["pause_state"] == "paused" and s["release_id"] == self.release
                and not s["renewal_expired"] and not s["unresolved"] and s["inflight"] == 0
                and s["config_version"] == self.state["config_version"]
                and pointer(s) in (pair(self.old), pair(self.new)), "Unconfirmed pause or changed pool")

    def guard(self):
        s = self.status()
        self.check_pause(s)
        if s["renew_until_ms"] <= self.clock.time() * 1000 + 300000:
            self.command("renew", ttl="15m")
            s = self.status()
            self.check_pause(s)
            require(s["renew_until_ms"] > self.clock.time() * 1000 + 300000, "Renewal failed")
        return s

    def capacity(self, ids=None):
        response = self.c.api("capacity", ids=ids or [], config=self.cfg)
        require(response["sufficient"] is True, "Insufficient serving capacity")

    def fixed(self):
        live = self.c.discover()
        check_native_hosts(live, self.new["runner"])
        if "hosts" in self.state:
            require(live == self.state["hosts"], "Frozen inventory changed")
        return live

    def snapshot(self):
        registry = self.c.registry()
        plans = self.c.api("inventory")["instances"]
        hosts = self.state["hosts"]
        require(set(hosts) == set(registry) == set(plans), "Inventory, registration and plan mismatch")
        for i, old in self.state.get("initial", {}).items():
            current = registry[i][0]
            require(all(old[k] == current[k] for k in ("runner_id", "vm_instance_id", "data_disk_ref"))
                    and plans[i]["verified"] is True and plans[i]["retiring"] is False
                    and plans[i]["plan_id"] == hosts[i]["plan"] and plans[i]["vm_instance_id"] == i,
                    f"Host or plan changed for {i}")
        return registry, plans

    def checked(self, ids, target, stopped=False, previous=None):
        reg, plans = self.snapshot()
        return {i: check_version(self.state["hosts"][i], reg[i], plans[i],
                                  int(self.clock.time()*1000), digest=target["runner"]["binary_digest"],
                                  stopped=stopped, previous=previous[i] if previous else None)
                for i in ids}

    def freeze(self):
        s = self.guard()
        live = self.fixed()
        require(live and len(live) == s["instances"], "Empty or incomplete inventory")
        if "hosts" in self.state:
            return
        self.state["hosts"] = live
        reg, plans = self.snapshot()
        initial = {}
        for key, vm in live.items():
            digest = reg[key][0]["binary_digest"]
            require(digest in (self.old["runner"]["binary_digest"], self.new["runner"]["binary_digest"]),
                    f"Unexpected executable on {key}")
            initial[key] = check_version(vm, reg[key], plans[key], int(self.clock.time()*1000), digest=digest)
        self.state["initial"] = initial
        self.save()

    def probe(self, records, *, stopped):
        report = self.c.api("probe", hosts=records, stopped=stopped)
        require(report["hosts"] == records and report["reconciled"] is True
                and report["operations_settled"] is True and report["release_owns_stop"] is stopped
                and report["other_stops_cleared"] is True and report["accepting"] is not stopped,
                "Unconfirmed operations, stop ownership or Runner admission")

    def wait(self, batch, condition):
        while self.clock.time() < batch["deadline"]:
            self.guard()
            self.capacity(batch["ids"])
            result = condition()
            if result and self.clock.time() < batch["deadline"]:
                return result
            self.clock.sleep(5)
        raise Blocked(f"Timed out on {batch['ids']}")

    def until_ready(self, batch, condition):
        def check():
            try:
                return condition()
            except Blocked:
                return False
        return self.wait(batch, check)

    def schedule(self, action, ids):
        groups = batches([self.state["hosts"][i] for i in ids], self.cfg)
        for index, (group, seconds) in enumerate(groups):
            self.state["batches"].append(dict(action=action, ids=group, wait=seconds,
                wait_budget=max(seconds, 300 if index == 0 else 30),
                zone=self.state["hosts"][group[0]]["zone"],
                assignment=assignment_id(self.release, [action, index], self.c.env)))
        self.state["direction"] = action
        self.save()

    def withdraw(self, batch):
        if batch.get("withdrawn") or "dispatch" not in batch:
            return
        current = self.c.os.inspect(batch)
        if not batch.get("retiring"):
            require(current is not None, "Unknown OS Config dispatch")
            batch["retiring"] = True
            self.save()
            batch["delete_operation"] = self.c.os.retire(batch)
            self.save()
        # OS Config also rolls out policy removal. Allow its configured
        # minimum wait in addition to the polling and convergence budget.
        limit = self.clock.time() + batch.get("wait_budget", batch["wait"]) + 300
        while self.c.os.inspect(batch) is not None:
            self.guard()
            require(self.clock.time() < limit, "Policy retirement unconfirmed")
            self.clock.sleep(5)
        batch["withdrawn"] = True
        self.save()

    def stop(self, batch):
        ids = batch["ids"]
        if "before" not in batch:
            reg, plans = self.snapshot()
            before = {}
            held = {}
            for i in ids:
                current = reg[i][0]
                stopped = batch["action"] == "rollback" and current["draining"] == "1"
                before[i] = check_version(self.state["hosts"][i], reg[i], plans[i],
                                          int(self.clock.time()*1000), digest=current["binary_digest"],
                                          stopped=stopped)
                if stopped:
                    held[i] = before[i]
            if held:
                # A failed upgrade can leave its own dispatch fence in place.
                # Capture the exact stopped process before sending any new stop.
                self.probe(held, stopped=True)
                batch["held"] = held
            if batch["action"] == "deploy":
                expected = self.state["initial"].copy()
                for done in self.state["batches"]:
                    expected.update(done.get("ready", {}))
                for i, record in expected.items():
                    current = check_version(self.state["hosts"][i], reg[i], plans[i],
                                            int(self.clock.time()*1000), digest=record["binary_digest"])
                    require(current == record, f"Unplanned admission or process change on {i}")
            # Budget separately for OS Config deployment, continuous local
            # observation and OS Config removal. Persist once, never extend
            # on resume. The pool pause still requires independent renewal.
            deadline = self.clock.time() + 900 + 3 * batch.get("wait_budget", batch["wait"])
            batch.update(before=before, deadline=deadline, stop_id=str(uuid.uuid4()))
            self.save()
        if "stopped" not in batch:
            held = batch.get("held", {})
            if held:
                self.probe(held, stopped=True)
            pending = {i: entry for i, entry in batch["before"].items() if i not in held}
            if not pending:
                batch["stopped"] = held
                self.save()
                return
            reply = self.c.api("stop", hosts=pending, request_id=batch["stop_id"])
            require(reply["request_id"] == batch["stop_id"] and reply["reservations_closed"] is True,
                    "API has not fenced the batch")

            def stopped():
                reg, plans = self.snapshot()
                evidence = held.copy()
                for i, prev in pending.items():
                    value = check_version(self.state["hosts"][i], reg[i], plans[i],
                                          int(self.clock.time()*1000), digest=prev["binary_digest"], stopped=True)
                    require(value["boot_seq"] == prev["boot_seq"]
                            and value["runner_process_id"] == prev["runner_process_id"]
                            and int(value["control_rev"]) > int(prev["control_rev"])
                            and value["control_rev"] == str(reply["control_revs"][i]),
                            f"Wrong fence revision for {i}")
                    evidence[i] = value
                self.probe(evidence, stopped=True)
                return evidence
            batch["stopped"] = self.until_ready(batch, stopped)
            self.save()

    def reopen(self, batch, target):
        ids = batch["ids"]
        if "resume_id" not in batch:
            require(self.clock.time() < batch["deadline"], "Deadline passed before admission")
            current = self.checked(ids, target, stopped=True)
            require(current == batch["recovered"], "Recovered process changed")
            self.probe(current, stopped=True)
            batch["resume_id"] = str(uuid.uuid4())
            self.save()
        self.guard()
        self.fixed()
        result = self.c.api("resume", request_id=batch["resume_id"], hosts=batch["recovered"])
        require(result["request_id"] == batch["resume_id"] and result["other_stops_cleared"] is True,
                "API cannot attribute the stop")

        def resumed():
            evidence = self.checked(ids, target)
            for i, rec in evidence.items():
                original = batch["recovered"][i]
                require(rec["runner_process_id"] == original["runner_process_id"]
                        and rec["boot_seq"] == original["boot_seq"]
                        and int(rec["control_rev"]) > int(original["control_rev"]),
                        f"Runner did not confirm resume for {i}")
            self.probe(evidence, stopped=False)
            return evidence

        batch["ready"] = self.until_ready(batch, resumed)
        self.save()

    def run_batch(self, batch, target, interruption=None):
        ids = batch["ids"]
        self.guard()
        self.fixed()
        self.capacity(ids)
        if "ready" in batch:
            require(self.checked(ids, target) == batch["ready"], "Previously accepted Runner changed")
            return
        self.stop(batch)
        require(self.clock.time() < batch["deadline"], "Batch deadline passed")
        if "recovered" not in batch:
            if "dispatch" not in batch:
                hosts = [self.state["hosts"][i] for i in ids]
                reg, plans = self.snapshot()
                for i, old in batch["stopped"].items():
                    current = check_version(self.state["hosts"][i], reg[i], plans[i],
                                            int(self.clock.time()*1000), digest=old["binary_digest"], stopped=True)
                    require(old == current, "Stopped host changed before dispatch")
                self.probe(batch["stopped"], stopped=True)
                self.guard()
                selection = exact_selection(self.fixed(), hosts)
                if "native_sha256" in target["runner"]:
                    source = self.old if batch["action"] == "deploy" else self.new
                    require(all(item["binary_digest"] == source["runner"]["binary_digest"]
                                for item in batch["stopped"].values()), "Unexpected native source version")
                batch["policy"] = policy(target["runner"], selection, batch["wait"], stopped=batch["stopped"])
                batch["dispatch"] = self.clock.time()
                self.save()
                batch["operation"] = self.c.os.send(batch)
                self.save()
            # Never create again on timeout. Inspect the durable assignment id.
            batch["revision"] = self.wait(batch, lambda: self.c.os.compliant(batch))
            self.save()

            def restored():
                evidence = self.checked(ids, target, stopped=True, previous=batch["stopped"])
                self.probe(evidence, stopped=True)
                return evidence

            verified = self.until_ready(batch, restored)
            # Conservative start after every member was observed on the new
            # revision. Restart the wait on interrupted observation.
            start = self.clock.time()
            self.wait(batch, lambda: self.clock.time() - start >= batch["wait"])
            require(self.c.os.compliant(batch) == batch["revision"] and restored() == verified,
                    "Compliance or process changed during observation")
            batch["compliant"] = {i: batch["revision"] for i in ids}
            batch["recovered"] = verified
            self.save()
        # Avoid two policies fighting over the same installed path.
        self.withdraw(batch)
        if interruption and "interrupted_request" not in batch:
            # The policy is gone. Do not inject during a POST or a pointer change.
            require(pointer(self.guard()) == pair(self.old), "Premature stable pointer")
            self.fixed()
            require(batch["withdrawn"] and self.c.os.inspect(batch) is None
                    and batch["compliant"] == {i: batch["revision"] for i in ids}
                    and self.checked(ids, target, stopped=True) == batch["recovered"],
                    "Unconfirmed interruption boundary")
            self.probe(batch["recovered"], stopped=True)
            batch["interrupted_request"] = interruption[0]
            self.save()
            raise RehearsalInterrupted("mock batch stopped before admission")
        self.reopen(batch, target)

    def abort(self):
        for batch in self.state["batches"]:
            require("dispatch" not in batch and self.c.os.inspect(batch) is None,
                    "Cannot abort an issued or uncertain OS Config operation")
        require(pointer(self.guard()) == pair(self.old), "Stable pointer changed")
        for batch in self.state["batches"]:
            if "before" in batch and "ready" not in batch:
                batch["deadline"] = self.clock.time()+900
                self.stop(batch)
                batch["recovered"] = batch["stopped"]
                self.reopen(batch, self.old)

    def rollback(self):
        self.guard()
        for batch in self.state["batches"]:
            self.withdraw(batch)
        reg, _ = self.snapshot()
        ids = []
        for i, (record, _, _) in reg.items():
            digest = record["binary_digest"]
            require(re.fullmatch("sha256:[a-f0-9]{64}", digest), f"Unknown running version on {i}")
            if digest != self.old["runner"]["binary_digest"]:
                if "native_sha256" in self.new["runner"]:
                    require(digest == self.new["runner"]["binary_digest"], f"Unknown native executable on {i}")
                ids.append(i)
            elif record["draining"] == "1":
                # A failed upgrade may have restored the original process.
                # It must still pass the same ownership and admission gates.
                b = self.state.setdefault("already_restored", {}).setdefault(i, dict(action="rollback", ids=[i]))
                # The original executable is already running. No OS policy
                # will be issued, but stop ownership must still be proven.
                b.setdefault("wait", 0)
                self.stop(b)
                b["recovered"] = b["stopped"]
                self.reopen(b, self.old)
        self.schedule("rollback", ids)

    def finish(self, target, outcome, defer_resume=False):
        status = self.guard()
        self.fixed()
        self.probe(self.checked(self.state["hosts"], target), stopped=False)
        if outcome != "ABORTED":
            verification = self.c.api("verify-image", artifact=target)
            require(verification["artifact"] == target and verification["qualified"] is True,
                    "Unverified new-machine image")
        if pointer(status) != pair(target):
            expected = self.old if outcome == "SUCCESS" else self.new
            require(pointer(status) == pair(expected), "Unexpected previous stable pointer")
            self.command("set-stable", expected_revision=status["revision"],
                         expected_tag=expected["tag"], expected_sha256=expected["sha256"], **pair(target))
        require(pointer(self.guard()) == pair(target), "Stable pointer readback mismatch")
        self.fixed()
        self.probe(self.checked(self.state["hosts"], target), stopped=False)
        self.state.update(after=pair(target), outcome=outcome)
        self.save()
        if defer_resume:
            return "PAUSED"
        extra = {"no_dispatch": "true"} if outcome == "ABORTED" else {}
        self.command("resume", outcome=outcome, **pair(target), **extra)
        return self.confirm()

    def confirm(self):
        status = self.status()
        require(status["pause_state"] == "active" and status["release_id"] is None
                and status["mode"] == self.state["mode"] and status["verified"]
                and pointer(status) == self.state["after"], "Release did not resume")
        self.state["resumed_revision"] = status["revision"]
        self.save()
        return self.state["outcome"]

    def resume(self):
        self.reconcile()
        outcome = self.state.get("outcome")
        require(outcome in ("ABORTED", "SUCCESS", "ROLLED_BACK"), "Missing completed rollout evidence")
        if self.state["commands"][-1]["action"] == "resume":
            return self.confirm()
        target = self.new if outcome == "SUCCESS" else self.old
        require(pair(target) == self.state["after"] == pointer(self.guard()), "Stable pointer changed")
        if outcome == "ABORTED":
            self.abort()
        else:
            require(all("withdrawn" in b for b in self.state["batches"] if "dispatch" in b),
                    "Pending policy")
        return self.finish(target, outcome)

    def run(self, action="deploy", defer_resume=False, *, interruption=None):
        self.reconcile()
        if self.state["commands"] and self.state["commands"][-1]["action"] == "resume":
            return self.confirm()
        require(action == "deploy" or "mode" in self.state, "No existing release to recover")
        self.pause()
        self.freeze()
        if interruption:
            expected = interruption[1]
            require(action == "deploy" and mock_pair(self.c.env, self.old, self.new)
                    and len(expected) == 1 and self.state["hosts"] == expected
                    and self.state["initial"][next(iter(expected))]["binary_digest"] == self.old["runner"]["binary_digest"],
                    "Rehearsal target changed after freeze")
        if action == "abort":
            self.abort()
            return self.finish(self.old, "ABORTED", defer_resume)
        if action == "rollback" and self.state.get("direction") != action:
            self.rollback()
        elif "direction" not in self.state:
            pending = [i for i, r in self.state["initial"].items()
                       if r["binary_digest"] != self.new["runner"]["binary_digest"]]
            self.schedule("deploy", pending)
        require(action == self.state["direction"], "Cannot continue a withdrawn deployment")
        target = self.new if action == "deploy" else self.old
        for batch in self.state["batches"]:
            if batch["action"] == action:
                self.run_batch(batch, target, interruption)
        return self.finish(target, "SUCCESS" if action == "deploy" else "ROLLED_BACK", defer_resume)


def verify_batch(clients, path, target, ids, clock=time):
    """Re-check a specific admitted batch using the saved compliance reports.

    Assignments have already been withdrawn before admission, so the original
    revision evidence and the exact accepted process must survive together.
    """
    state = json.loads(Path(path).read_bytes())
    identity = state["identity"]
    action = state["direction"]
    require(identity["release_id"] == clients.release_id and identity["project"] == clients.project
            and identity["env"] == clients.env and identity["region"] == clients.region
            and identity["candidate" if action == "deploy" else "previous"] == target,
            "Different rollout or target")
    require(clients.discover() == state["hosts"], "Changed inventory")
    selected = [b for b in state["batches"] if b["action"] == action and sorted(b["ids"]) == sorted(ids)]
    require(len(selected) == 1, "Expected an exact rollout batch")
    batch = selected[0]
    require(batch.get("withdrawn") and batch.get("revision") and batch.get("ready")
            and batch.get("compliant") == {i: batch["revision"] for i in ids}, "Missing compliance evidence")
    current = ready(clients, len(ids), 0, digest=target["runner"]["binary_digest"], ids=ids, clock=clock)
    require(current == batch["ready"] and all(
        r["runner_process_id"] != batch["before"][i]["runner_process_id"]
        and int(r["boot_seq"]) > int(batch["before"][i]["boot_seq"])
        and r["data_disk_ref"] == batch["before"][i]["data_disk_ref"] for i, r in current.items()),
        "Actual Runner differs from the accepted batch")
    return current


def ready(clients, minimum, timeout, digest=None, ids=None, clock=time):
    deadline = clock.time() + timeout
    while True:
        try:
            hosts = clients.discover(fixed=False)
            registry = clients.registry()
            plans = clients.api("inventory")["instances"]
            wanted = ids or list(hosts)
            require(len(set(wanted)) == len(wanted), "Duplicate target hosts")
            verified, failures = {}, {}
            for i in wanted:
                try:
                    verified[i] = check_version(hosts[i], registry[i], plans[i], int(clock.time()*1000),
                                                digest=digest)
                except (KeyError, Blocked) as error:
                    failures[i] = str(error)
            require(len(verified) >= minimum and (not ids or not failures),
                    f"Need {minimum} hosts. Ready {len(verified)}. Unavailable {failures}")
            if verified:
                response = clients.api("probe", hosts=verified, stopped=False)
                require(response["hosts"] == verified and response["accepting"] is True
                        and response["reconciled"] is True and response["operations_settled"] is True
                        and response["other_stops_cleared"] is True and response["release_owns_stop"] is False,
                        "Admission probe failed")
            return verified
        except (KeyError, Blocked) as error:
            if clock.time() >= deadline:
                raise Blocked(f"Runners not ready: {error}") from error
            clock.sleep(5)


def main(tool="rollout"):
    parser = argparse.ArgumentParser(prog=tool)
    parser.add_argument("--env", choices=["dev", "stage", "prod", "ultra"], required=True)
    for key in ("project", "region", "release-id"):
        parser.add_argument("--" + key, required=True)
    release = tool in ("rollout", "pause-autoscaler", "resume-autoscaler")
    for key in ("candidate", "sha256"):
        parser.add_argument("--" + key, required=release or tool == "verify-runner-version")
    if release:
        for key in ("state", "previous", "previous-sha256"):
            parser.add_argument("--" + key, required=True)
        parser.add_argument("--config", type=Path)
        parser.add_argument("--defer-resume", action="store_true")
        parser.add_argument("--action", choices=["deploy", "rollback", "abort"], default="deploy")
    else:
        if tool == "verify-runner-version":
            parser.add_argument("--state", required=True)
        parser.add_argument("--minimum", type=int, default=1)
        parser.add_argument("--timeout", type=int, default=900)
        parser.add_argument("--instance", action="append")
    args = parser.parse_args()
    require(re.fullmatch(r"[a-zA-Z0-9._-]{1,128}", args.release_id), "Invalid release id")
    c = Clients(args.env, name(args.project), name(args.region), args.release_id)
    if args.env == "ultra" and release:
        require(os.environ.get("CP_RELEASE_IDENTITY") ==
                f"ultra-release@{args.project}.iam.gserviceaccount.com",
                "Unexpected OS Config identity")
    if tool == "discover-runners":
        hosts = c.discover(fixed=False)
        return dict(hosts=hosts, missing_labels=[i for i in hosts if not hosts[i]["labels"]["boxlite-host"]])
    if not release:
        require(0 <= args.timeout <= 900 and args.minimum >= 0, "Invalid wait bounds")
        if tool == "verify-runner-version":
            require(args.instance, "Explicit VM instance ids required")
            return verify_batch(c, args.state, artifact(args.candidate, args.sha256, args.env), args.instance)
        verified = ready(c, args.minimum, args.timeout, ids=args.instance)
        if args.candidate:
            target = artifact(args.candidate, args.sha256, args.env)["runner"]["binary_digest"]
            require(all(v["binary_digest"] == target for v in verified.values()), "Unexpected initial version")
        return verified
    config = {}
    if args.config and not Path(args.state).exists():
        config = rollout_options(json.loads(args.config.read_bytes()), args.env)
    job = Rollout(c, args.state, artifact(args.previous, args.previous_sha256, args.env),
                  artifact(args.candidate, args.sha256, args.env), config)
    if tool == "pause-autoscaler":
        job.pause()
        return job.guard()
    if tool == "resume-autoscaler":
        return job.resume()
    return dict(outcome=job.run(args.action, args.defer_resume), release_id=c.release_id, evidence=args.state)


if __name__ == "__main__":
    print(json.dumps(main()))
