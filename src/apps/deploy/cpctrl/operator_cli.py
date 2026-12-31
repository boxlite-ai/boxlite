"""Operator commands are separate from the managed execution and approval APIs."""
import os
from pathlib import Path

from release import candidate, operator_profile, sdk

SERVICES = sorted(candidate.CONFIG)
COMPONENTS = [*SERVICES, "runner", "migrate"]


def add_commands(commands):
    from cpctrl import ck_cli, roles
    from release import connection_card
    roles.add(commands)
    connection_card.add(commands)
    ck_cli.add(commands)
    init = commands.add_parser("init", allow_abbrev=False, help="bind private ultra settings on this Mac")
    init.add_argument("environment", choices=["ultra"])
    init.add_argument("--zone", required=True)
    init.add_argument("--host-key", required=True, help="independent ED25519 SHA256 fingerprint")
    init.add_argument("--ca", type=Path, required=True)
    init.add_argument("--ca-sha256", required=True, help="independent X.509 DER fingerprint")
    init.add_argument("--port", type=int, default=18443)
    init.add_argument("--data-location", required=True, choices=["us", "us-east5"])
    init.add_argument("--replace", action="store_true")
    doctor = commands.add_parser("doctor", help="check dependencies without creating a plan")
    doctor.add_argument("environment", choices=["ultra"])
    doctor.add_argument("--component", choices=COMPONENTS)
    doctor.add_argument("--target-tag")
    doctor.add_argument("--target-sha256")
    for name in ("deploy", "rollback", "configure"):
        task = commands.add_parser(name, allow_abbrev=False)
        task.add_argument("component", choices={"deploy": COMPONENTS, "rollback": SERVICES, "configure": ["api"]}[name])
        if name in ("deploy", "configure"):
            task.add_argument("--api-runtime", required=name == "configure",
                              help="replace ultra API overrides with a JSON object, {} resets")
        if name == "deploy":
            task.add_argument("--commit", required=True, help="full source commit")
        if name == "rollback":
            task.add_argument("--controller-recovery", action="store_true",
                              help="restore the verified Autoscaler under an independent freeze")
            task.add_argument("--tag", required=True)
            task.add_argument("--sha256", required=True)
        task.add_argument("--reason", help="non-sensitive audit reason")
        task.add_argument("--plan-only", action="store_true", help="stop before apply; deploy uploads a candidate")
    view = commands.add_parser("operator-view", allow_abbrev=False, help="management-host observations")
    view.add_argument("--component", choices=COMPONENTS)
    view.add_argument("--doctor", action="store_true")
    view.add_argument("--request-id")
    view.add_argument("--controller-recovery", action="store_true")
    view.add_argument("--target-tag")
    view.add_argument("--target-sha256")
    sdk.add_parser(commands)


def add_release_commands(commands):
    watch = commands.add_parser("watch", help="follow one local writer without resubmitting")
    watch.add_argument("request_id")
    status = commands.add_parser("status", help="observe local history or one request without resubmitting")
    status.add_argument("request_id", nargs="?")
    resume = commands.add_parser("resume", help="continue the exact original release")
    resume.add_argument("request_id")


def selected(args):
    return (args.command in {"init", "login", "version", "access", "doctor", "deploy", "rollback", "configure", "sdk", "ck"}
            or args.command == "status" and args.environment
            or args.command == "release" and args.verb in ("status", "resume", "watch"))


def invoke(args):
    if (args.local_ultra or args.managed_ultra or args.region or os.getenv("GITHUB_ACTIONS")
            or os.getenv("CP_MANAGEMENT_SHA256")):
        raise ValueError("use the personal ultra workstation")
    if args.command == "sdk" and args.verb == "key":
        return sdk.run(args, None)
    if not os.getenv("CP_TOOL_MANIFEST") or os.getenv("CP_OPS_ISOLATED") != "1":
        raise ValueError("install the verified Mac operator bundle first")
    if args.command == "init":
        return operator_profile.initialize(args)
    if args.command in ("login", "version"):
        from release import connection_card
        return connection_card.run(args)
    profile = operator_profile.load()
    if (profile.project != candidate.ULTRA_PROJECT or os.getenv("CP_MANUAL_PROFILE")
            or any(os.getenv(k, v) != v for k, v in profile.environment().items())):
        raise ValueError("private profile override or incorrect project")
    os.environ.update(profile.environment())
    if args.command == "access":
        if profile.management_sha256 != os.environ["CP_TOOL_MANIFEST"]:
            raise ValueError("Access administration requires the exact management version.")
        from cpctrl import roles
        return roles.run(args, profile)
    if args.command == "ck":
        from cpctrl import ck_cli
        return ck_cli.run(args, profile)
    if args.command == "sdk":
        return sdk.run(args, profile)
    from release import operator_flow
    return operator_flow.run(args, profile)
