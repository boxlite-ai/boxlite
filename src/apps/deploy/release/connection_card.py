"""Bootstrap an ultra workstation with a separately authenticated, credential-free card."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
from dataclasses import asdict, replace

from release import candidate, operator_profile as profiles, state
from release.rollout import write_record


def add(commands):
    commands.add_parser("version", help="show local and approved management versions")
    login = commands.add_parser("login", allow_abbrev=False, help="verify personal access and bind an ultra card")
    login.add_argument("environment", choices=["ultra"])
    action = login.add_mutually_exclusive_group()
    action.add_argument("--card", help="approved JSON file or immutable gs:// object")
    action.add_argument("--export-card", type=Path, help="create a private connection card outside Git")
    login.add_argument("--sha256", help="independent SHA-256 of the connection card")
    login.add_argument("--for-client", help="explicitly approve this compatible client manifest for export")
    login.add_argument("--replace", action="store_true", help="replace an existing binding after verification")


def _path(name):
    return Path(os.getenv("CP_OPERATOR_CWD", ".")) / name


def _read(name, expected):
    if not re.fullmatch(candidate.HASH, expected or ""):
        raise ValueError("Get the approved card SHA-256 separately. Supply --sha256.")
    if name.startswith("gs://"):
        from cpctrl import workstation
        if not re.fullmatch(r"gs://ultra-(?!mock-)[a-z0-9-]{1,56}/operator-cards/" + expected + r"[.]json", name):
            raise ValueError("Expected a digest-addressed ultra connection card.")
        project = profiles.output("gcloud", "config", "get-value", "project")
        account = workstation.account(project=project)
        try:
            raw = subprocess.check_output(["gcloud", "storage", "cat", name, "--account", account,
                                           "--project", project, "--quiet"], stderr=subprocess.PIPE, timeout=30)
        except subprocess.SubprocessError:
            raise ValueError("Cannot fetch the card. Check your personal object read grant and gcloud login.") from None
    else:
        raw = profiles.private_file(_path(name).absolute()).encode()
    if len(raw) > 16384 or hashlib.sha256(raw).hexdigest() != expected:
        raise ValueError("Connection card digest mismatch. Do not use this copy.")
    doc = json.loads(raw, object_pairs_hook=candidate.distinct)
    if (not isinstance(doc, dict) or set(doc) != {"format", "profile", "certificate"}
            or type(doc["format"]) is not int or doc["format"] != 1
            or not isinstance(doc["certificate"], str) or not isinstance(doc["profile"], dict)):
        raise ValueError("Unsupported connection card.")
    cfg = doc["profile"]
    if (set(cfg) != set(profiles.Profile.__annotations__) - {"ca_path"}
            or cfg.get("client_sha256") != os.environ["CP_TOOL_MANIFEST"]
            or not cfg.get("host_public_key") or not cfg.get("management_ops_sha256")
            or cfg.get("protocol") != 1 or not re.fullmatch(candidate.HASH, cfg.get("ca_sha256", ""))):
        raise ValueError("Incompatible card or client. Run cpctrl version and obtain the matching card.")
    if (cfg["client_sha256"] == cfg["management_sha256"]
            and cfg["management_ops_sha256"] != os.environ["CP_OPS_SHA256"]):
        raise ValueError("Conflicting approved tool digests.")
    # Ignore the sender's filesystem entirely. No caller-controlled path is imported.
    path = profiles.home() / ("https-ca-" + cfg["ca_sha256"] + ".crt")
    pem = doc["certificate"]
    import ssl
    if hashlib.sha256(ssl.PEM_cert_to_DER_cert(pem)).hexdigest() != cfg["ca_sha256"]:
        raise ValueError("Invalid connection card certificate.")
    if not path.exists():
        _create(path, pem.encode("ascii"))
    return profiles.Profile(**cfg, ca_path=path).validate()


def _create(path, raw):
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as f:
        f.write(raw)
        f.flush()
        os.fsync(f.fileno())


def _export(args):
    from cpctrl import workstation
    cfg = profiles.load()
    if cfg.management_sha256 != os.environ["CP_TOOL_MANIFEST"]:
        raise ValueError("Export using the exact management version.")
    user = workstation.account(project=cfg.project)
    vm = profiles.output("gcloud", "compute", "instances", "describe", cfg.instance,
                         "--account", user, "--project", cfg.project, "--zone", cfg.zone, "--format=value(id)")
    if not re.fullmatch(r"[1-9][0-9]+", vm):
        raise ValueError("Management identity unknown.")
    cfg = replace(cfg, client_sha256=args.for_client or cfg.management_sha256,
                  management_ops_sha256=os.environ["CP_OPS_SHA256"],
                  host_public_key=profiles.public_key(cfg, vm)).validate()
    settings = asdict(cfg)
    del settings["ca_path"]
    raw = (json.dumps(dict(format=1, profile=settings, certificate=cfg.ca_path.read_text("ascii")),
                      sort_keys=True, indent=2) + "\n").encode()
    dest = _path(args.export_card).absolute()
    if dest.resolve() != dest or any((p / ".git").exists() for p in dest.parents):
        raise ValueError("Export the private connection card outside any checkout.")
    _create(dest, raw)
    return dict(status="VERIFIED", sha256=hashlib.sha256(raw).hexdigest(),
                client=cfg.client_sha256, management=cfg.management_sha256, protocol=cfg.protocol)


def _verify(cfg):
    try:
        uid = profiles.output(*profiles.ssh(cfg, share=False), 'test "$(id -u)" = "$(cat /proc/self/loginuid)" && id -u')
    except subprocess.SubprocessError:
        raise ValueError("IAP login failed. Check personal gcloud login, OS Login key and IAP access.") from None
    if not re.fullmatch("[1-9][0-9]{0,9}", uid) or int(uid) >= 2**32 - 1:
        raise ValueError("Management login UID unavailable.")
    return int(uid)


def run(args):
    if args.command == "version":
        value = dict(status="VERIFIED", client=os.environ["CP_TOOL_MANIFEST"], protocol=1,
                     commit=os.environ.get("CP_OPS_COMMIT"))
        if (profiles.home() / "operator-profile.json").exists():
            try:
                cfg = profiles.load()
            except (ValueError, OSError, TypeError, KeyError):
                value.update(binding="CHECK_CARD")
            else:
                value.update(binding="APPROVED", expected_management=cfg.management_sha256)
        return value
    if args.export_card:
        if args.sha256 or args.replace:
            raise ValueError("Export does not change your local binding.")
        return _export(args)
    if args.for_client or (not args.card and (args.sha256 or args.replace)):
        raise ValueError("Use --for-client with --export-card, and --sha256/--replace with --card.")
    cfg = _read(args.card, args.sha256) if args.card else profiles.load()
    if any(os.getenv(k, v) != v for k, v in cfg.environment().items()):
        raise ValueError("Remove conflicting environment overrides before login.")
    uid = _verify(cfg)
    if args.card:
        dest = profiles.home() / "operator-profile.json"
        record = dict(asdict(cfg), ca_path=str(cfg.ca_path))
        with state.locked(profiles.home()):
            if dest.exists():
                if json.loads(profiles.private_file(dest)) != record:
                    if not args.replace:
                        raise ValueError("Existing binding differs. Verify both versions, then use --replace.")
                    write_record(dest, record)
            else:
                state.publish(dest, record)
    return dict(status="VERIFIED", environment="ultra", operator_uid=uid, protocol=cfg.protocol,
                next="Check role access separately with cpctrl ck query 'SELECT 1' or cpctrl doctor ultra.")
