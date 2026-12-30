"""Parse operator requests without granting privileges or performing writes."""
import argparse
import contextlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import uuid

from cpctrl.output import emit
from release import candidate, dispatch, engine, plan, state, targets
from release.discovery import Blocked


def options(value):
    return json.loads(value, object_pairs_hook=candidate.distinct)


class Parser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, "cpctrl: invalid arguments, see --help\n")


def parser():
    command = Parser(prog="cpctrl", allow_abbrev=False)
    mode = command.add_mutually_exclusive_group()
    mode.add_argument("--local-ultra", action="store_true", help="Mac-only ultra rehearsal")
    mode.add_argument("--managed-ultra", action="store_true", help="dedicated ultra Linux management VM")
    command.add_argument("--env", choices=["ultra"])
    command.add_argument("--region")
    command.add_argument("--output", choices=["json", "text"], default="text")
    commands = command.add_subparsers(dest="command", required=True)
    certificates = commands.add_parser("cert", help="native ultra certificate bootstrap").add_subparsers(
        dest="verb", required=True)
    for verb in ("init", "install", "status", "verify"):
        cert = certificates.add_parser(verb, allow_abbrev=False)
        cert.add_argument("--directory", required=True, type=Path, help="private deployment directory")
        if verb == "init":
            cert.add_argument("--offline", required=True, type=Path, help="separate offline CA directory")
        else:
            cert.add_argument("--trust-pub-sha256", required=True, help="approved SHA256 of trust.pub")
    lifecycle = commands.add_parser("env").add_subparsers(dest="verb", required=True)
    for verb in ("create", "destroy", "test", "status", "preview", "recover", "deliver", "retire-mock",
                 "export-network", "import-network", "reclaim-network", "publisher"):
        env = lifecycle.add_parser(verb, allow_abbrev=False)
        env.add_argument("environment", choices=["ultra"])
        if verb == "export-network":
            env.add_argument("--zone", required=True)
        if verb in ("create", "destroy", "test"):
            env.add_argument("--jobs", type=int, choices=range(1, 9))
        if verb == "test":
            from release.checks import CHECKS
            mode = env.add_mutually_exclusive_group()
            mode.add_argument("--check", action="append", choices=sorted(set(CHECKS) | {"scaler-iam"}))
            mode.add_argument("--plan-sizing", choices=("step", "restore"),
                              help="only prepare four individual rehearsal plans, never apply")
        if verb in ("deliver", "retire-mock"):
            env.add_argument("--plan-id", required=True)
            env.add_argument("--request-id", required=True)
        if verb == "deliver":
            env.add_argument("--management-zone")
            env.add_argument("--management-generation")
        if verb == "recover":
            recovery = env.add_mutually_exclusive_group()
            recovery.add_argument("--complete-telemetry", action="store_true",
                                  help="complete a partial telemetry stack without replacing any resources")
            recovery.add_argument("--complete-rbac", action="store_true",
                             help="create only the missing autoscaler Role and RoleBinding")
        if verb == "destroy":
            env.add_argument("--keep-network", action="store_true",
                             help="remove dependent stacks before detaching a private management host")
        if verb == "create":
            env.add_argument("--module", action="append", choices=sorted(state.INFRA - {"all"}))
            env.add_argument("--rehearsal-release", metavar="UUID",
                             help="new ultra mock generation only, regional database and one read node")
    commands.add_parser("status").add_argument("environment", nargs="?", choices=["ultra"])
    from cpctrl import operator_cli
    operator_cli.add_commands(commands)
    commands.add_parser("preflight", help="check the ultra project without changing resources")
    for name in ("health", "capabilities"):
        commands.add_parser(name).add_argument("component")
    commands.add_parser("show").add_argument("plan_id")
    approval = commands.add_parser("approval-message", allow_abbrev=False)
    approval.add_argument("plan_id")
    approval.add_argument("--digest", required=True)
    approval.add_argument("--phase", choices=["apply", "resume"], required=True)
    approval.add_argument("--entry", choices=["manual", "actions"], required=True)
    approval.add_argument("--approver", required=True)
    approval.add_argument("--actor", required=True)
    approval.add_argument("--reason", required=True)
    approval.add_argument("--expires", type=int, required=True)
    releases = commands.add_parser("release").add_subparsers(dest="verb", required=True)
    releases.add_parser("inspect").add_argument("release_id")
    operator_cli.add_release_commands(releases)
    fetch = releases.add_parser("fetch-inputs", allow_abbrev=False,
                                help="verify branch CI files and the approved private pool profile")
    fetch.add_argument("--output-dir", type=Path, required=True)
    profile = releases.add_parser("export-profile", allow_abbrev=False,
                                  help="prepare a private ultra build profile for other operators")
    profile.add_argument("--spec", type=Path, required=True)
    profile.add_argument("--profile-file", type=Path, required=True)
    pack = releases.add_parser("pack", allow_abbrev=False, help="assemble native disks offline on Linux")
    publish = releases.add_parser("publish", allow_abbrev=False, help="publish prebuilt native ultra artifacts")
    components = []
    for component in sorted(candidate.COMPONENTS):
        task = releases.add_parser("publish-" + component, allow_abbrev=False,
                                   help=f"publish only {component} against a pinned native release")
        task.add_argument("--version", required=True)
        task.add_argument("--base-version", required=True)
        task.add_argument("--base-sha256", required=True)
        task.add_argument("--spec", type=Path, required=True)
        if component in ("api", "runner", "autoscaler"):
            task.add_argument("--" + component, type=Path, required=True)
        task.add_argument("--output-dir", type=Path)
        task.add_argument("--preflight", action="store_true", help="read and verify the base without publishing")
        task.add_argument("--base-data-location", choices=["us"], help="pin a legacy US data image")
        components.append(task)
    publish.add_argument("--base-data-location", choices=["us"], help="pin an existing legacy US data image")
    for task in (pack, publish):
        task.add_argument("--version", required=True, help="unused manual-vMAJOR.MINOR.PATCH version")
        task.add_argument("--spec", type=Path, required=True)
        for component in ("api", "runner", "autoscaler"):
            task.add_argument("--" + component, type=Path, required=True)
        task.add_argument("--output-dir", type=Path, required=task is pack, help="new private output directory")
    source = publish.add_mutually_exclusive_group()
    source.add_argument("--base-version", help="reuse a compatible package-v1 host without disk assembly")
    publish.add_argument("--base-sha256", help="independently pinned base candidate digest")
    source.add_argument("--packed-dir", type=Path, help="verified offline pack from the ultra management VM")
    source.add_argument("--pack-job", help="transfer this verified management job directly to the private bucket")
    publish.add_argument("--management-generation", help="verified management generation for --pack-job")
    publish.add_argument("--management-zone", help="check the attached management VM over IAP")
    publish.add_argument("--pack-sha256", help="independent SHA-256 returned by the authenticated pack job")
    checks = publish.add_mutually_exclusive_group()
    checks.add_argument("--check-only", action="store_true", help="validate pinned files offline without uploads")
    checks.add_argument("--preflight", action="store_true", help="also check Linux tools and read cloud destinations")
    verify = releases.add_parser("verify", allow_abbrev=False, help="read back a manual publication without writing")
    verify.add_argument("--version", required=True)
    verify.add_argument("--sha256", required=True)
    verify.add_argument("--base-data-location", choices=["us"], help="pin a legacy US data image on readback")
    for task in (fetch, publish, pack, verify, *components):
        task.add_argument("--source-commit", help="full application commit, defaults to the tool revision")
    query = commands.add_parser("operation").add_subparsers(dest="verb", required=True).add_parser("get")
    query.add_argument("request_id")
    query.add_argument("--watch", action="store_true")
    query.add_argument("--timeout", type=int, default=300)
    for verb in ("plan", "apply", "resume"):
        p = commands.add_parser(verb, allow_abbrev=False)
        p.add_argument("--options", type=options)
        p.add_argument("--tag", "--to")
        p.add_argument("--sha256")
        p.add_argument("--request-id")
        p.add_argument("--release-id")
        if verb == "plan":
            p.add_argument("component")
            p.add_argument("action")
            p.add_argument("--spec", type=Path)
            for field in NUMERIC + TEXT:
                p.add_argument("--" + field, type=int if field in NUMERIC else str)
        else:
            p.add_argument("plan_id")
            p.add_argument("--digest")
            p.add_argument("--reason", required=True)
            p.add_argument("--component")
            p.add_argument("--action")
            flag = "--rehearse-interruption" if verb == "apply" else "--finish-region-cutover"
            p.add_argument(flag, action="store_true", dest="drill",
                           help="explicit single-request Mac IAM mock rehearsal only")
    return command


NUMERIC = ("count", "replicas", "hpa-min", "hpa-max", "node-limit", "cpus", "read-nodes",
           "shards", "storage-gib", "config-version", "expected-version", "previous-version")
TEXT = ("ttl", "runner", "cpu", "memory", "cpu-limit", "memory-limit", "machine-type",
        "previous-tag", "previous-sha256")


def request(args):
    supplied = vars(args)
    if args.spec:
        if args.options is not None or args.spec.stat().st_size > 16384:
            raise ValueError("invalid specification")
        spec = options(args.spec.read_bytes())
        if not isinstance(spec, dict) or set(spec) - {"options", "tag", "sha256", "request_id", "release_id"}:
            raise ValueError("invalid specification keys")
        for name, value in spec.items():
            if supplied[name] is not None:
                raise ValueError("duplicate specification")
            supplied[name] = value
    opts = {} if args.options is None else args.options
    if not isinstance(opts, dict):
        raise ValueError("object options required")
    for field in NUMERIC + TEXT:
        key = field.replace("-", "_")
        if supplied[key] is not None:
            if key in opts:
                raise ValueError("duplicate option")
            opts[key] = supplied[key]
    if args.component == "runner" and args.action in ("recover", "rollback", "abort") and not args.release_id:
        raise ValueError("original release ID required")
    if args.component in targets.INFRA and args.tag is None and args.sha256 is None:
        args.tag, args.sha256 = dispatch.source()
    if args.component == "runner" and args.action in ("rollback", "abort") and not args.tag:
        release = inspect_release(args.ctx, args.release_id)
        identity = release["rollout"]["identity"]
        args.tag, args.sha256 = identity["candidate"]["tag"], identity["candidate"]["sha256"]
        opts.setdefault("previous_tag", identity["previous"]["tag"])
        opts.setdefault("previous_sha256", identity["previous"]["sha256"])
    return dict(environment=args.env, component=args.component, action=args.action,
                tag=args.tag, sha256=args.sha256, options=opts,
                request_id=args.request_id or str(uuid.uuid4()), release_id=args.release_id or str(uuid.uuid4()))


def inspect_release(ctx, release_id):
    work = ctx.directory / state.identifier(release_id)
    if work.is_symlink() or not work.is_dir():
        raise ValueError("unknown release")
    active = ctx.directory / "active.json"
    owner = state.read(active) if active.exists() else {}
    result = dict(status="VERIFIED", release_id=release_id, active=owner.get("release_id") == release_id)
    for name in ("rollout", "mock-smoke"):
        path = work / (name + ".json")
        if path.exists():
            result[name] = state.read(path)
    result["requests"] = sorted({state.read(p)["request_id"] for p in work.glob("audit-*.json")})
    return result


def invoke(args):
    from cpctrl import operator_cli
    if args.command == "ck" and args.managed_ultra:
        if args.verb != "serve" or args.output != "json" or args.region:
            raise ValueError("expected the managed query transport")
        from release import ck
        return ck.serve(sys.stdin.buffer)
    if operator_cli.selected(args):
        return operator_cli.invoke(args)
    if args.command == "operator-view" and not args.managed_ultra:
        raise ValueError("operator view requires the management host")
    if args.command == "cert":
        if args.local_ultra or (not args.managed_ultra and args.env != "ultra"):
            raise ValueError("explicit ultra certificate scope required")
        if args.verb == "init":
            if args.managed_ultra:
                raise ValueError("initialize roots offline")
            return engine.certificates(args.env, args.verb, args.directory, offline=args.offline,
                                       passphrase_file=Path(os.environ["CP_CERT_PASSPHRASE_FILE"]))
        if not args.managed_ultra:
            return engine.certificates(args.env, args.verb, args.directory, pin=args.trust_pub_sha256)
    if args.command == "release" and args.verb != "inspect":
        from cpctrl import publisher
        return publisher.run(args)
    if args.managed_ultra:
        from cpctrl import management
        return management.invoke(args)
    if args.local_ultra:
        from cpctrl.workstation import REGION, Operator, Workstation
        from infra import isolation
        args.env, args.region = args.env or "ultra", args.region or REGION
        writable = Path.home() / ".boxlite-cpctrl/operator.json"
        if writable.is_symlink():
            raise ValueError("unsafe binding")
        iam = writable.exists() and state.read(writable).get("mode") == "iam"
        if not iam and args.command == "plan" and (args.component != "network" or args.action != "apply" or args.spec):
            raise ValueError("local binding only previews the ultra network")
        if not iam and args.command not in ("preflight", "capabilities", "plan"):
            raise ValueError("local binding is read-only")
        with contextlib.ExitStack() as stack:
            before = os.environ.copy()
            def restore():
                os.environ.clear()
                os.environ.update(before)
            stack.callback(restore)
            ctx = Workstation.open(args.env, args.region)
            stack.callback(isolation.workstation.reset, isolation.workstation.set(os.environ["CLOUDSDK_CORE_ACCOUNT"]))
            if isinstance(ctx, Operator):
                from release import lifecycle
                stack.callback(isolation.writer.reset, isolation.writer.set(ctx.actor))
                if args.command == "env":
                    if args.verb == "publisher":
                        raise ValueError("use the management launcher")
                    if args.verb in ("export-network", "reclaim-network"):
                        from release import managed_network
                        return managed_network.transfer(ctx, getattr(args, "zone", None))
                    if args.verb == "test":
                        from release import checks
                        return checks.execute(ctx, args.check, args.jobs or 4, args.plan_sizing)
                    if args.verb in ("deliver", "retire-mock"):
                        from release import delivery
                        return delivery.execute(ctx, args.plan_id, args.request_id, retire=args.verb == "retire-mock",
                                                generation=getattr(args, "management_generation", None),
                                                zone=getattr(args, "management_zone", None))
                    return lifecycle.manage(ctx, args.verb, getattr(args, "module", None),
                                            workers=getattr(args, "jobs", None) or 4,
                                            rehearsal_release=getattr(args, "rehearsal_release", None),
                                            keep_network=getattr(args, "keep_network", False),
                                            complete_rbac=getattr(args, "complete_rbac", False),
                                            complete_telemetry=getattr(args, "complete_telemetry", False))
                if args.command not in ("preflight", "capabilities"):
                    if args.command in ("apply", "resume") and not args.digest:
                        raise ValueError("pinned plan digest required")
                    lifecycle.connect(ctx)
                    record = lifecycle.current(ctx)
                    if "rehearsal" in record:
                        from infra import rehearsal
                        lifecycle.check_channel(record)
                        stack.callback(rehearsal.enabled.reset, rehearsal.enabled.set(True))
            elif iam:
                raise ValueError("binding changed")
            return execute(args, ctx)
    if args.command == "env":
        raise ValueError("local IAM binding required")
    if not args.env or not args.region:
        raise ValueError("--env and --region required")
    return execute(args, plan.Context.load(args.env, args.region))


def execute(args, ctx):
    if args.command == "operator-view":
        from release import operator_view
        return operator_view.snapshot(ctx, args)
    if args.command == "cert":
        return engine.certificates(args.env, args.verb, args.directory, pin=args.trust_pub_sha256, ctx=ctx)
    if args.command == "preflight":
        return engine.preflight(ctx)
    if args.command == "plan":
        args.ctx = ctx
        return engine.preview(ctx, request(args))
    if args.command in ("apply", "resume"):
        keys = ("component", "action", "request_id", "release_id", "tag", "sha256", "options")
        supplied = {k: vars(args)[k] for k in keys if vars(args)[k] is not None}
        if ctx.run and (not args.digest or not {"component", "action", "request_id", "release_id"} <= supplied.keys()):
            raise ValueError("incomplete workflow plan reference")
        return engine.apply(ctx, args.plan_id, args.digest, args.reason,
                            resume=args.command == "resume", constraints=supplied, drill=args.drill)
    if args.command == "approval-message":
        doc, checksum = ctx.load_plan(args.plan_id, args.digest)
        if not args.reason.strip() or plan.sanitize(args.reason) != args.reason:
            raise ValueError("non-sensitive reason required")
        return dict(approver=candidate.match(plan.PRINCIPAL, args.approver), expires=args.expires,
                    role=doc["scope"]["role"], phase=args.phase, digest=checksum, reason=args.reason,
                    actor=candidate.match(plan.PRINCIPAL, args.actor), entry=args.entry)
    if args.command == "show":
        doc, checksum = ctx.load_plan(args.plan_id)
        return dict(status="PLANNED", digest=checksum, **doc)
    if args.command == "operation":
        if not 1 <= args.timeout <= 18000:
            raise ValueError("invalid watch timeout")
        deadline = time.monotonic() + args.timeout
        while True:
            result = engine.operation(ctx, args.request_id)
            if not args.watch or result["status"] != "ACCEPTED" or time.monotonic() >= deadline:
                return result
            time.sleep(min(2, max(0, deadline - time.monotonic())))
    if args.command == "release":
        return inspect_release(ctx, args.release_id)
    client = engine.new_client(ctx, str(uuid.uuid4()))
    component = getattr(args, "component", "runner")
    if args.command == "capabilities":
        return {"status": "VERIFIED", "component": component,
                "actions": {a: plan.role(component, a) for a in targets.actions(component)},
                "requires_live_preview": True}
    snapshot = targets.adapter(component).health(component, client)
    status = "VERIFIED"
    if args.command == "health" and any(snapshot.get(k) is False for k in ("healthy", "ready", "verified")):
        status = "FAILED"
    return dict(status=status, component=component, observed=snapshot)


def main(argv=None):
    start = time.monotonic_ns()
    args = parser().parse_args(argv)
    try:
        result = invoke(args)
        if args.command == "approval-message":
            sys.stdout.write(plan.canonical(result).decode())
            return 0
    except BlockingIOError:
        result = dict(status="BLOCKED", reason="ENVIRONMENT_BUSY")
    except json.JSONDecodeError:
        result = dict(status="BLOCKED", reason="invalid structured response")
    except (ValueError, Blocked) as error:
        result = dict(status="BLOCKED", reason=str(error)[:256])
    except (OSError, RuntimeError, LookupError, TypeError, AttributeError, subprocess.SubprocessError) as error:
        # Exceptions from external tools may contain credentials or entire command lines.
        result = dict(status="BLOCKED", reason=type(error).__name__)
        if args.command in ("apply", "resume", "operation"):
            result["status"] = "UNKNOWN"
    if args.command == "ck" and args.verb == "query" and args.output == "text" and result["status"] == "VERIFIED":
        from cpctrl import ck_cli
        ck_cli.display(result)
        return 0
    return emit(result, args, start)


def compat(req, region):
    state.validate(req)
    argv = ["--env", req["environment"], "--region", region, "--output", "json"]
    if req["action"] == "preview":
        argv.extend(["plan", req["component"], "apply" if req["component"] in state.INFRA else "deploy"])
    else:
        argv.extend(["apply", os.environ["CP_PLAN_ID"], "--digest", os.environ["CP_PLAN_DIGEST"],
                     "--reason", os.environ["CP_REASON"], "--component", req["component"], "--action", req["action"]])
    for key in ("request_id", "release_id", "tag", "sha256"):
        argv.extend(["--" + key.replace("_", "-"), req[key]])
    return main(argv + ["--options", json.dumps(req["options"])])
