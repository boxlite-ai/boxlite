"""Pin the immutable part of a Native Runner host separately from its online binary."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess

from release import host_disk
from release.candidate import APPS, HASH, digest, match

SOURCE = APPS / "deploy/runner-image"
UNIT = "/etc/systemd/system/runner-next.service"
INPUTS = {
    "shim": "/opt/boxlite/runtime/boxlite-shim",
    "guest": "/opt/boxlite/runtime/boxlite-guest",
    "kernel": "/opt/boxlite/kernel/vmlinux",
    "guest-mke2fs": "/opt/boxlite/runtime/guest-mke2fs",
    "guest-resize2fs": "/opt/boxlite/runtime/guest-resize2fs",
}
SCRIPTS = {
    UNIT: SOURCE / "native-runner.service",
    "/opt/boxlite/bin/native_boot.py": SOURCE / "native_boot.py",
    "/opt/boxlite/bin/install-runner-next": SOURCE.parent / "scripts/install-runner-next",
}


def encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def trust_directory():
    if "CP_RUNNER_TRUST_DIR" in os.environ:
        return Path(os.environ["CP_RUNNER_TRUST_DIR"])
    return Path(os.environ["CP_NATIVE_RUNTIME_DIR"]) / "trust"


def manifest(spec, *, trust=None):
    native = spec.get("native")
    if not isinstance(native, dict) or set(native) != {*INPUTS, "profile"}:
        raise ValueError("expected a Native Runner profile and five runtime checksums")
    for name in INPUTS:
        match(HASH, native[name])
    boot = runpy.run_path(str(SOURCE / "native_boot.py"))
    boot["validate_profile"](native["profile"])
    files = {path: digest(src) for path, src in SCRIPTS.items()}
    pin = native["profile"].get("trust_pub_sha256")
    if pin:
        try:
            trusted = boot["trust_digests"](trust or trust_directory(), pin)
        except (KeyError, OSError, subprocess.SubprocessError):
            raise ValueError("invalid or missing Runner issuer trust inputs") from None
        files.update({"/opt/boxlite/trust/" + name: sha for name, sha in trusted.items()})
    elif os.getenv("CP_RUNNER_TRUST_DIR"):
        raise ValueError("Runner issuer trust directory requires a pinned public key")
    for name in ("guest-mke2fs", "guest-resize2fs"):
        files[INPUTS[name]] = native[name]
    # These inputs cannot be replaced by the online binary installer. A
    # journal schema change must invalidate a binary-only rollback as well.
    compatibility = hashlib.sha256(encode([
        match(HASH, spec["base_raw_sha256"]), spec["runtime"],
        digest(APPS / "runner/src/next/store/schema.sql"),
    ])).hexdigest()
    host = dict(schema=1, journal=3, compatibility_sha256=compatibility, files=files, shim=native["shim"],
                guest=native["guest"], kernel=native["kernel"], profile=native["profile"])
    if "program_source" in spec:
        if spec["program_source"] != "package-v1" or "mock_tag" in spec:
            raise ValueError("unsupported Runner program source")
        host.update(program_source="package-v1",
                    release_bucket=match(r"ultra-(?!mock-)[a-z0-9](?:[a-z0-9-]{0,55}[a-z0-9])?", spec["bucket"]))
    return encode(host)


def fingerprints(spec, raw):
    # Private build settings can change independently of git. Never publish the
    # profile, builder paths or local disk configuration in a release manifest.
    return host_pins(spec, hashlib.sha256(raw).hexdigest())


def host_pins(spec, native):
    match(HASH, native)
    inputs = {key: spec[key] for key in (
        "base_raw_sha256", "template_version", "runtime", "image_project", "bucket")}
    inputs.update(native_sha256=native, data_image=spec.get("data_image"))
    return dict(native_sha256=native, build_sha256=hashlib.sha256(encode(inputs)).hexdigest())


def check_elf(path, *, packaged_runner=False):
    boot = runpy.run_path(str(SOURCE / "native_boot.py"))
    if packaged_runner and path.stat().st_size > boot["MAX_PROGRAM"]:
        raise ValueError("oversized Runner binary")
    boot["check_elf"](path)


def preflight(spec, *, require_base=True):
    """Check the builder's inputs before any upload. Installation rechecks staged bytes."""
    try:
        runtime = Path(os.environ.get("CP_NATIVE_RUNTIME_DIR") or "")
        if not os.getenv("CP_NATIVE_RUNTIME_DIR") or not runtime.is_dir():
            raise ValueError("missing Native Runner runtime")
        for key, dest in INPUTS.items():
            path = runtime / Path(dest).name
            check_elf(path)
            if digest(path) != match(HASH, spec["native"][key]):
                raise ValueError(f"Native Runner checksum mismatch for {key}")
        if not require_base:
            # Only a separately pinned management job may supply the disk proof.
            match(HASH, spec["base_raw_sha256"])
            return
        base = Path(os.environ.get("CP_BASE_RAW") or "")
        if (base.is_symlink() or not base.is_file() or base.stat().st_size == 0
                or digest(base) != match(HASH, spec["base_raw_sha256"])):
            raise ValueError("untrusted base image")
    except OSError:
        raise ValueError("unreadable Native Runner build input") from None


def install(work, raw, execute):
    """Stage all pinned inputs before opening the guest for writing."""
    runtime = Path(os.environ["CP_NATIVE_RUNTIME_DIR"])
    profile = json.loads(raw)
    files = dict(profile["files"])
    for name, dest in INPUTS.items():
        local = work / Path(dest).name
        if (runtime / local.name).is_symlink() or not (runtime / local.name).is_file():
            raise ValueError("expected a regular Native Runner input")
        shutil.copyfile(runtime / local.name, local)
        check_elf(local)
        if name in profile:
            files[dest] = profile[name]
    for dest, src in SCRIPTS.items():
        shutil.copyfile(src, work / Path(dest).name)
    for dest in files:
        if dest.startswith("/opt/boxlite/trust/"):
            name = Path(dest).name
            shutil.copyfile(trust_directory() / name, work / name)
    (work / "native.json").write_bytes(raw)
    files["/opt/boxlite/native.json"] = hashlib.sha256(raw).hexdigest()
    if "program_source" not in profile:
        check_elf(work / "runner-next")
        files["/opt/boxlite/bin/runner-next"] = digest(work / "runner-next")

    commands = ["mkdir-p /var/lib/boxlite", "mkdir-p /etc/systemd/system/multi-user.target.wants"]
    for directory in sorted({Path(dest).parent for dest in files}):
        commands.append(f"mkdir-p {directory}")
    modes = {}
    for dest, expected in files.items():
        filename = Path(dest).name
        if digest(work / filename) != expected:
            raise ValueError(f"Native Runner checksum mismatch for {filename}")
        public = dest.startswith("/opt/boxlite/trust/") or filename in ("native.json", "vmlinux", "runner-next.service")
        mode = "0644" if public else "0755"
        modes[dest] = int(mode, 8)
        commands.extend([f"upload {filename} {dest}", f"chown 0 0 {dest}", f"chmod {mode} {dest}"])
    commands.extend([f"ln-sf {UNIT} /etc/systemd/system/multi-user.target.wants/runner-next.service",
                     "sync"])
    with execute("guestfish", "--rw", cwd=work, session=True) as write:
        # Never upload through an existing link or into a special device.
        checks = "".join(f"is-symlink {p}\nexists {p}\nis-file {p}\n" for p in files)
        results = write(checks).splitlines()
        if len(results) != 3 * len(files) or any(results[i:i+3] not in (
                ["false", "false", "false"], ["false", "true", "true"]) for i in range(0, len(results), 3)):
            raise ValueError("unsafe Native Runner upload destination")
        write("\n".join(commands) + "\n")
    return files, modes


def verify(read, files, modes):
    attrs = read("".join(f"lstatns {path}\n" for path in files))
    host_disk.check_files(attrs, modes.values())
    # Per-host credentials must never be cloned into another Runner.
    absent = ["/etc/boxlite/tls/rpc.key", "/etc/boxlite/tls/rpc.crt", "/etc/boxlite/tls/rpc-ca.crt",
              "/etc/boxlite/tls/rpc-issue.json",
              "/opt/boxlite/bin/mock-runner-env", "/var/lib/boxlite-native.binding",
              "/var/lib/boxlite/runner.sqlite", "/var/lib/boxlite/runner.disk"]
    if "/opt/boxlite/bin/runner-next" not in files:
        absent.extend("/opt/boxlite/bin/runner-next" + suffix for suffix in ("", ".identity", ".previous"))
    required = ["/usr/bin/openssl", "/usr/sbin/mke2fs", "/usr/sbin/debugfs", "/usr/sbin/resize2fs"]
    checks = [f"{op} {path}" for path in absent for op in ("exists", "is-symlink")]
    checks.extend(f"is-file {path}" for path in required)
    if read("\n".join(checks)).splitlines() != ["false"] * (2 * len(absent)) + ["true"] * len(required):
        raise ValueError("Native Runner image readback failed, missing host tools or unclean base disk")
    if read("".join(f"checksum sha256 {dest}\n" for dest in files)).splitlines() != list(files.values()):
        raise ValueError("Native Runner image readback failed, incorrect file contents")
