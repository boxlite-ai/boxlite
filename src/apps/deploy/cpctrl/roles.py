"""Personal management admin commands. No project or cluster IAM changes."""
import json
import subprocess

from release import candidate, ck_discovery, operator_profile

ADMIN = "sudo -n /usr/local/bin/cpctrl access-admin"


def add(commands):
    group = commands.add_parser("access", help="manage ultra OS Login roles", allow_abbrev=False)
    verbs = group.add_subparsers(dest="verb", required=True)
    verbs.add_parser("list", allow_abbrev=False, help="list local managed roles and external reader UIDs")
    for name in ("grant", "revoke"):
        p = verbs.add_parser(name, allow_abbrev=False)
        p.add_argument("user", help="verified OS Login POSIX name")
        p.add_argument("--uid", type=int, required=True, help="independently verified numeric login UID")
        p.add_argument("--role", required=True, choices=["telemetry-reader", "publisher"])
        p.add_argument("--apply", action="store_true", help="change local access after reviewing preview")
    p = verbs.add_parser("refresh-ck", allow_abbrev=False, help="discover and verify the Ready CK Pod over IAP")
    p.add_argument("--auto", action="store_true", help="require existing management read access for each lookup")
    p.add_argument("--apply", action="store_true", help="persist the verified address and discovery mode")


def run(args, profile):
    ssh = operator_profile.ssh(profile, share=False)
    data = dict(manifest=profile.management_sha256, action=args.verb, apply=getattr(args, "apply", False))
    if args.verb in ("grant", "revoke"):
        data.update(user=args.user, uid=args.uid, role=args.role)
    elif args.verb == "refresh-ck":
        data.update(ip=ck_discovery.discover(profile, ssh), auto=args.auto)
    try:
        proc = subprocess.run([*ssh, ADMIN], input=json.dumps(data).encode(), capture_output=True, timeout=60)
        result = json.loads(proc.stdout, object_pairs_hook=candidate.distinct)
        if (proc.returncode or result["status"] not in ("VERIFIED", "BLOCKED", "UNKNOWN")
                or result["action"] != args.verb or result["apply"] != data["apply"]):
            raise ValueError("unconfirmed response")
        return result
    except (OSError, ValueError, LookupError, TypeError, subprocess.SubprocessError):
        return dict(status="UNKNOWN" if data["apply"] else "BLOCKED",
                    reason="Check admin sudo and run cpctrl access list before any further changes")
