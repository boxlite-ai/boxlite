"""One interactive request per operation, backed by the existing environment lock."""
from contextlib import contextmanager
import json
import os
import shlex
import subprocess
import sys
import time
import uuid

from cpctrl import workstation
from kubernetes import workload_tuning
from release import build_profile, candidate, operator_candidate, operator_profile, plan, state
from release import operator_progress as progress
from release.rollout import write_record


ERRORS = (OSError, ValueError, RuntimeError, LookupError, TypeError, subprocess.SubprocessError)
HINTS = {
    "host": "Check personal OS Login, pinned host key, IAP and the management launcher.",
    "profile": "Check private profile hash and object read access.",
    "ci": "Check GitHub login, build evidence and the approved tool commit.",
    "inspect": "Check the release identity, pool, target resources and generation.",
    "prepare": "Check green CI artifacts, current template, base pins and registry access.",
    "source": "Verify Git access and that the requested commit is on the release branch.",
    "inputs": "Check GitHub login, CI completion, artifact expiry and private build profile access.",
    "preflight": "Check component compatibility, registry access, base image pins and build tools.",
    "publish": "Inspect the original candidate receipt. Never upload an unknown submission again.",
    "plan": "Check compatibility, migration order and target permissions.",
    "apply": "Inspect the original request. Do not repeat the write.",
    "resume": "Use the original request and ensure the previous writer has exited.",
    "observe": "Verify the original intent, operation owner and receipt.",
    "readback": "Reconcile the original upload receipt. Do not create another candidate.",
    "RELEASE_IAM_UNCONFIRMED": "Verify the scoped release identity and target permissions with the administrator.",
    "PERSONAL_IAM_UNCONFIRMED": "Check the listed permissions for your own delivery account before uploading.",
    "ENVIRONMENT_BUSY": "Inspect the active release and wait for its owner. Never delete an active lock.",
    "POOL_NOT_VERIFIED": "Check pause ownership, pool reconciliation and stable candidate pins.",
    "HOST_KEY_MISMATCH": "Verify the host fingerprint with the administrator. Do not bypass SSH checks.",
    "RATE_LIMITED": "Check personal login and API quota before continuing with the same request.",
    "LOGIN_REQUIRED": "Refresh your personal login and verify the selected account.",
    "LOCAL_KEY_REQUIRED": "Complete initial IAP login and verify the SSH key is private and owned by you.",
    "TRANSPORT_FAILED": "Check IAP access, the management host and your OS Login identity.",
    "TOOL_MISMATCH": "Check the approved client and management versions against your connection card.",
}


def remote(command, *args, delivery=None):
    argv = ["sudo", "-n", "-u", "cpctrl", "-H", "/usr/local/bin/cpctrl", "--output", "json", *args]
    cmd = [*command, shlex.join(argv)]
    if delivery:
        from release import delivery_channel
        if args[0] not in ("apply", "resume"):
            raise ValueError("delivery requires an authorized write")
        code, data = delivery_channel.exchange(cmd, *delivery)
    else:
        proc = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True,
                              timeout=1800 if args[0] in ("apply", "resume") else 300)
        if proc.returncode not in (0, 3, 4, 5, 6):
            raise subprocess.CalledProcessError(proc.returncode, "ssh", stderr=proc.stderr)
        code = proc.returncode
        data = json.loads(proc.stdout, object_pairs_hook=candidate.distinct)
    if code not in (0, 3, 4, 5, 6):
        raise subprocess.CalledProcessError(code, "ssh")
    if not isinstance(data, dict) or data.get("status") != {
            0: "PLANNED" if args[0] == "plan" else "VERIFIED",
            3: "BLOCKED", 4: "FAILED", 5: "UNKNOWN", 6: "ACCEPTED"}[code]:
        raise ValueError("invalid management receipt")
    return data


def check_identity(view, profile):
    if (view.get("management") != profile.management_sha256
            or view.get("tool") != (profile.management_ops_sha256 or os.environ["CP_OPS_SHA256"])
            or type(view.get("uid")) is not int
            or view["uid"] <= 0):
        raise ValueError("unverified management tool or OS Login UID")
    return dict(generation=state.identifier(view["generation"]), uid=view["uid"],
                tool=view["tool"], management=view["management"])


def diagnostics(args, profile, command):
    checks, timings = {}, {}

    def check(step, fn):
        start = time.monotonic_ns()
        try:
            fn()
            checks[step] = "VERIFIED"
        except (ValueError, OSError, RuntimeError, LookupError, subprocess.SubprocessError):
            checks[step] = HINTS[step]
        timings[step] = (time.monotonic_ns() - start) // 1000

    params = ["operator-view"]
    if args.command == "doctor":
        params.append("--doctor")
        if args.component:
            params += ["--component", args.component]
        if args.target_tag or args.target_sha256:
            params += ["--target-tag", candidate.match(candidate.TAG, args.target_tag),
                       "--target-sha256", candidate.match(candidate.HASH, args.target_sha256)]
        check("ci", lambda: operator_profile.output("gh", "auth", "status"))
        check("profile", lambda: build_profile.read_profile(profile.build_sha256, workstation.account))
    try:
        with progress.reporting("inspect"):
            result = remote(command, *params)
            if "management" in result:
                check_identity(result, profile)
            elif result["status"] == "VERIFIED":
                raise ValueError("missing management identity")
    except ERRORS as exc:
        issue = progress.diagnosis(exc)
        return dict(status="BLOCKED", stage="inspect", issue=issue, hint=HINTS.get(issue, HINTS["inspect"]),
                    local_checks=checks, local_us=timings)
    if (args.command == "doctor" and args.component == "runner" and result.get("status") == "VERIFIED"
            and result["observed"].get("native_replacement") is True):
        from release import release_permissions
        pool = result["observed"]
        base = dict(tag=pool["stable_candidate_tag"], sha256=pool["stable_manifest_sha256"])
        failures = release_permissions.personal(workstation.operator(workstation.account()), base, profile.bucket)
        if failures:
            result.update(status="BLOCKED", access=failures, reasons=["PERSONAL_IAM_UNCONFIRMED"])
    if any(v != "VERIFIED" for v in checks.values()):
        result["status"] = "BLOCKED"
    return dict(result, local_checks=checks, local_us=timings)


def confirm(prompt, token):
    if not sys.stdin.isatty():
        return False
    print(f"{prompt}\nType {token} to confirm:", file=sys.stderr, flush=True)
    return sys.stdin.readline().strip() == token


def summary(record):
    fields = ("request_id", "release_id", "action", "component", "commit", "tag", "sha256",
              "plan_id", "digest", "status", "stage", "step", "active_stage_us",
              "events", "result", "error", "issue", "reasons", "access")
    value = {k: record[k] for k in fields if k in record}
    value["stage_total_us"] = sum(event["elapsed_us"] for event in record["events"])
    if value["status"] != "VERIFIED":
        reasons = [reason for reason in record.get("reasons", []) if isinstance(reason, str)]
        for key in (*reasons, record.get("issue"), record.get("step"), record["stage"]):
            if key in HINTS:
                value["hint"] = HINTS[key]
                break
        if value["status"] == "FAILED":
            value["hint"] = "Inspect the failed operation and rollback eligibility before starting a new release."
            return value
        awaiting_receipt = record.get("dispatched") and (
            record["stage"] != "observe" or "INTENT_UNCONFIRMED" in reasons or "issue" in record)
        action = "status" if awaiting_receipt else "resume"
        value["next"] = "cpctrl release " + action + " " + record["request_id"]
        value.setdefault("hint", "Review the original request before continuing.")
    return value


def history(root):
    rows = []
    for path in sorted(root.glob("*/request.json"), key=lambda p: p.stat().st_mtime_ns, reverse=True)[:20]:
        record = state.read(path)
        if record["request_id"] != path.parent.name:
            raise ValueError("invalid request directory")
        rows.append({k: record[k] for k in ("request_id", "component", "action", "tag", "stage", "status")})
    return dict(status="VERIFIED", recent=rows)


class Flow:
    def __init__(self, profile, command, directory, record):
        self.profile, self.command, self.directory, self.record = profile, command, directory, record
        self.path = directory / "request.json"

    def save(self, **values):
        self.record.update(values)
        write_record(self.path, self.record)

    @contextmanager
    def stage(self, name):
        start = time.monotonic_ns()
        for key in ("error", "issue", "reasons", "step"):
            self.record.pop(key, None)
        self.save(stage=name, stage_started_ns=time.time_ns(),
                  status="UNKNOWN" if name in ("apply", "resume", "publish") else "BLOCKED")
        try:
            with progress.reporting(name, self.save):
                yield
        finally:
            self.record.pop("stage_started_ns", None)
            self.record["events"].append(dict(stage=name, elapsed_us=(time.monotonic_ns() - start) // 1000))
            self.save()

    def call(self, *args):
        if (args[0] in ("apply", "resume") and self.record["component"] == "runner"
                and self.record["target"].get("delegated") is True):
            return remote(self.command, *args, delivery=(self.directory, self.record))
        return remote(self.command, *args)

    def inspect(self):
        r = self.record
        # Once a candidate is staged the pool may legitimately contain two
        # versions. The replacement plan checks both inventories together.
        check = [] if r["component"] == "runner" and "sha256" in r else ["--doctor"]
        if r.get("controller_recovery"):
            check = ["--controller-recovery"]
        view = self.call("operator-view", *check, "--component", r["component"])
        r.pop("access", None)
        if view["status"] != "VERIFIED":
            if view.get("access"):
                self.save(access=view["access"])
            self.save(reasons=view.get("reasons") or [view.get("reason", "PRECHECK_FAILED")])
            raise ValueError("unconfirmed environment")
        identity = check_identity(view, self.profile)
        if r.get("controller_recovery"):
            if view.get("recovery") is not True or r["component"] != "autoscaler" or r["action"] != "rollback":
                raise ValueError("unconfirmed recovery scope")
            scope = dict(identity=identity, options=dict(controller_recovery=True))
            if r.get("scope", scope) != scope:
                raise ValueError("recovery identity changed")
            self.save(scope=scope)
            return
        pool = view["observed"]
        base = dict(tag=candidate.match(candidate.TAG, pool["stable_candidate_tag"]),
                    sha256=candidate.match(candidate.HASH, pool["stable_manifest_sha256"]))
        options = view["components"][r["component"]]["options"] if r["component"] in candidate.CONFIG else {}
        if r["component"] == "runner":
            if pool.get("native_replacement") is True:
                from release import release_permissions
                failures = release_permissions.personal(r["operator"], base, self.profile.bucket)
                if failures:
                    self.save(access=failures, reasons=["PERSONAL_IAM_UNCONFIRMED"])
                    raise ValueError("unconfirmed personal delivery permissions")
            options = dict(replacement=True, previous_tag=base["tag"], previous_sha256=base["sha256"])
        fingerprint = dict(identity=identity, base=base, options=options)
        if "api_runtime" in r:
            fingerprint["previous_runtime"] = options.get("api_runtime", {})
            if r["action"] == "configure":
                options = {}
            fingerprint["options"] = dict(options, api_runtime=workload_tuning.validate(r["api_runtime"]))
        if "scope" in r and r["scope"] != fingerprint:
            raise ValueError("environment or baseline changed")
        self.save(scope=fingerprint)

    def upload(self):
        r = self.record
        path = self.directory / "candidate"
        if not path.exists():
            path.mkdir(mode=0o700)
        if path.resolve() != path:
            raise ValueError("unexpected candidate path")
        base = r["scope"]["base"]
        if not (path / "prepared.json").exists():
            with self.stage("prepare"):
                operator_candidate.prepare(path, r["component"], r["commit"], r["tag"],
                                           base["tag"], base["sha256"], self.profile.data_location)
        prepared = state.read(path / "prepared.json")
        expected = dict(component=r["component"], sha=r["commit"], tag=r["tag"],
                        base_tag=base["tag"], base_sha256=base["sha256"],
                        location="us" if self.profile.data_location == "us" else None)
        if any(prepared[k] != v for k, v in expected.items()):
            raise ValueError("prepared candidate does not match original request")
        submitted = (path / "submitted.json").exists()
        if not submitted:
            r.pop("step", None)
            self.save(status="BLOCKED", stage="confirm-upload")
            if not confirm(f"Upload private candidate {r['component']} {r['tag']}?", "upload"):
                return False
        with self.stage("publish"):
            proof = operator_candidate.recover(path) if submitted else operator_candidate.publish(path)
            if (proof.get("status") != "VERIFIED" or proof.get("tag") != r["tag"]
                    or proof.get("sha") != r["commit"] or proof.get("published") is not True):
                self.save(issue=proof.get("issue", "UNVERIFIED_CANDIDATE"))
                return False
            self.save(sha256=candidate.match(candidate.HASH, proof["sha256"]))
        return True

    def plan(self):
        r = self.record
        args = ["plan", r["component"], r["action"], "--request-id", r["request_id"],
                "--release-id", r["release_id"], "--options", plan.canonical(r["scope"]["options"]).decode()]
        if r["action"] != "configure":
            args += ["--tag", r["tag"], "--sha256", r["sha256"]]
        doc = self.call(*args)
        if doc["status"] != "PLANNED":
            self.save(reasons=[doc.get("reason", "PLAN_BLOCKED")])
            return False
        expected = {key: r[key] for key in ("component", "action", "tag", "sha256", "request_id", "release_id")}
        expected.update(environment="ultra", options=r["scope"]["options"])
        identity = r["scope"]["identity"]
        if (doc["request"] != expected or doc["created_by"]["operator_uid"] != identity["uid"]
                or doc["scope"]["generation"] != identity["generation"]
                or doc["scope"]["tool"]["sha256"] != identity["tool"]):
            raise ValueError("plan identity changed")
        facts = doc["facts"]["target"]
        if r["component"] == "runner" and (facts.get("executable") is not True or facts.get("reasons") != []):
            self.save(reasons=facts.get("reasons") or ["REPLACEMENT_BLOCKED"])
            return False
        self.save(plan_id=state.identifier(doc["plan_id"]), digest=candidate.match(candidate.HASH, doc["digest"]),
                  target=plan.sanitize(facts), status="PLANNED")
        return True

    def observe(self):
        r = self.record
        proof = self.call("operator-view", "--request-id", r["request_id"])
        if proof.get("intent") is not True and proof.get("claim") is not True:
            return None
        for key in ("request_id", "release_id", "plan_id", "digest", "component", "action", "tag"):
            if proof.get(key) != r[key]:
                raise ValueError("observed another release")
        return proof

    def write(self, verb):
        r = self.record
        detail = dict(component=r["component"], action=r["action"], tag=r["tag"], sha256=r["sha256"],
                      plan_id=r["plan_id"], digest=r["digest"], reason=r["reason"], target=r["target"])
        token = r["request_id"] if r["component"] in ("runner", "migrate") else verb
        self.save(stage="confirm-" + verb)
        if not confirm(json.dumps(detail, ensure_ascii=False, sort_keys=True), token):
            return
        with self.stage(verb):
            self.save(dispatched=True)
            result = self.call(verb, r["plan_id"], "--digest", r["digest"], "--reason", r["reason"])
            if (result.get("request_id") != r["request_id"] or result.get("digest") != r["digest"]
                    or result.get("release_id") != r["release_id"] or result.get("plan_id") != r["plan_id"]):
                self.save(reasons=[result.get("reason", "RECEIPT_UNCONFIRMED")])
                return
            self.finish(result)

    def finish(self, receipt):
        keys = ("elapsed_us", "lock_us", "recheck_us", "operator_uid", "finished")
        self.save(status=receipt["status"], result={k: receipt[k] for k in keys if k in receipt})

    def proceed(self, *, plan_only=False):
        r = self.record
        if r["status"] in ("VERIFIED", "FAILED"):
            return
        if r.get("dispatched"):
            with self.stage("observe"):
                proof = self.observe()
                if proof is None:
                    self.save(status="UNKNOWN", reasons=["INTENT_UNCONFIRMED"])
                    return
                self.finish(proof)
                if proof["status"] in ("VERIFIED", "FAILED"):
                    return
            self.write("resume")
            return
        with self.stage("inspect"):
            self.inspect()
        if "sha256" not in r and not self.upload():
            return
        if "plan_id" not in r:
            with self.stage("plan"):
                if not self.plan():
                    return
        self.save(status="PLANNED", stage="planned")
        if not plan_only:
            self.write("apply")


def read_request(directory, account, profile):
    record = state.read(directory / "request.json")
    if (record["request_id"] != directory.name or record["operator"] != account
            or record["profile"] != plan.digest(profile.environment())
            or record["tool"] != profile.management_sha256
            or record.get("client", record["tool"]) != os.environ["CP_TOOL_MANIFEST"]):
        raise ValueError("owner, profile or tool changed")
    return record


def inspect_request(directory, account, profile, *, watch):
    record, busy = progress.follow(directory, lambda: read_request(directory, account, profile), watch)
    if busy:
        return dict(summary(record), status="ACCEPTED", writer_active=True,
                    next="cpctrl release watch " + record["request_id"],
                    hint="The local writer is active. Follow its progress without resubmitting.")
    if not record.get("dispatched"):
        return summary(record)
    # No write lock or re-dispatch: a lost receipt can only be resolved by
    # inspecting the identity-bound remote intent and result.
    current = dict(record, status="UNKNOWN", stage="observe")
    for key in ("reasons", "issue", "error", "result"):
        current.pop(key, None)
    try:
        with progress.reporting("observe"):
            proof = Flow(profile, operator_profile.ssh(profile), directory, record).observe()
    except ERRORS as exc:
        return summary(dict(current, error=type(exc).__name__, issue=progress.diagnosis(exc)))
    if proof:
        return dict(summary(dict(current, status=proof["status"])), observed=proof)
    return summary(dict(current, reasons=["INTENT_UNCONFIRMED"]))


def run(args, profile):
    root = workstation.private(operator_profile.home() / "requests")
    if args.command == "release" and not args.request_id:
        return history(root)
    reading = args.command == "release" and args.verb in ("status", "watch")
    try:
        with progress.reporting("host"):
            account = workstation.operator(workstation.account())
            if not reading:
                command = operator_profile.ssh(profile)
    except ERRORS as exc:
        issue = progress.diagnosis(exc)
        return dict(status="BLOCKED", stage="host", issue=issue, hint=HINTS.get(issue, HINTS["host"]))
    if args.command in ("doctor", "status"):
        return diagnostics(args, profile, command)
    if args.command == "release":
        rid = state.identifier(args.request_id)
    else:
        rid = str(uuid.uuid4())
    if reading:
        directory = root / rid
        if directory.resolve() != directory or not (directory / "request.json").is_file():
            raise ValueError("unknown local request, list request IDs with cpctrl release status")
        return inspect_request(directory, account, profile, watch=args.verb == "watch")
    directory = workstation.private(root / rid)
    with state.locked(directory):
        if args.command != "release":
            reason = args.reason or f"{args.command} {args.component}"
            if (not reason.strip() or not reason.isprintable() or reason.startswith("-")
                    or len(reason.encode()) > 512 or plan.sanitize(reason) != reason):
                raise ValueError("expected a short non-sensitive reason")
            request = dict(request_id=rid, release_id=str(uuid.uuid4()), action=args.command,
                           component=args.component, reason=reason, operator=account, events=[],
                           profile=plan.digest(profile.environment()), tool=profile.management_sha256,
                           client=os.environ["CP_TOOL_MANIFEST"],
                           stage="start", status="BLOCKED")
            if getattr(args, "api_runtime", None) is not None:
                if args.component != "api":
                    raise ValueError("--api-runtime requires api")
                request["api_runtime"] = workload_tuning.validate(
                    json.loads(args.api_runtime, object_pairs_hook=candidate.distinct))
            if args.command == "configure":
                request.update(tag=None, sha256=None)
            elif args.command == "deploy":
                request.update(commit=candidate.match("[0-9a-f]{40}", args.commit),
                               tag=operator_candidate.version(rid))
            else:
                request.update(tag=candidate.match(candidate.TAG, args.tag),
                               sha256=candidate.match(candidate.HASH, args.sha256))
            if getattr(args, "controller_recovery", False):
                if args.command != "rollback" or args.component != "autoscaler":
                    raise ValueError("recovery requires rollback autoscaler")
                request["controller_recovery"] = True
            state.publish(directory / "request.json", request)
            print("cpctrl request " + rid, file=sys.stderr, flush=True)
        record = read_request(directory, account, profile)
        flow = Flow(profile, command, directory, record)
        try:
            flow.proceed(plan_only=getattr(args, "plan_only", False))
        except ERRORS as exc:
            uncertain = record.get("dispatched") or record["stage"] == "publish"
            flow.save(error=type(exc).__name__, issue=progress.diagnosis(exc),
                      status="UNKNOWN" if uncertain else "BLOCKED")
        return summary(record)
