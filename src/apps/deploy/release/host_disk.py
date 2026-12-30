"""Isolated guestfish sessions and Ubuntu x86_64 boot checks for N4."""
from contextlib import contextmanager
import logging
import os
from pathlib import Path
import re
import secrets
import select
import signal
import stat
import subprocess
import time

ESP = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
DRIVER = "kernel/drivers/net/ethernet/google/gve/gve.ko"
COMMANDS = {
    "mkdir-p", "upload", "download", "chmod", "chown", "ln-sf", "sync",
    "lstatns", "exists", "is-file", "is-symlink", "checksum", "mountpoints",
    "part-get-parttype", "part-get-gpt-type", "file", "glob-expand", "umount-all",
}
FSCK = 'debug sh "e2fsck -fn {} && echo FSCK_CLEAN"'


def exchange(child, commands, deadline, timeout):
    # Non-TTY guestfish exits at the first error and flushes after every
    # command. A daemon round trip also fences downloads before host reads.
    lines = commands.splitlines()
    if not lines or any(not re.fullmatch(r'debug sh "e2fsck -fn /dev/sda[1-9][0-9]* && echo FSCK_CLEAN"', line)
                        and (not re.fullmatch(r"[a-z0-9-]+(?: [a-zA-Z0-9_./:+*-]+)*", line)
                             or line.split()[0] not in COMMANDS) for line in lines):
        raise ValueError("invalid image command")
    marker = "ready" + secrets.token_hex(24)
    pending = memoryview(("\n".join(lines) + "\necho-daemon " + marker + "\n").encode("ascii"))
    end = (marker + "\n").encode("ascii")
    result = bytearray()
    while True:
        wait = deadline - time.monotonic()
        if wait <= 0:
            raise subprocess.TimeoutExpired(child.args, timeout)
        readers, writers, _ = select.select([child.stdout], [child.stdin] if pending else [], [], wait)
        if writers:
            sent = os.write(child.stdin.fileno(), pending[:select.PIPE_BUF])
            pending = pending[sent:]
        if readers:
            block = os.read(child.stdout.fileno(), 16384)
            if not block:
                raise RuntimeError("guestfish stopped before completing disk checks")
            result.extend(block)
            if len(result) > 1 << 20:
                raise ValueError("excessive guestfish response")
            if not pending and result.endswith(end):
                return result[:-len(end)].decode("utf-8")


@contextmanager
def session(mode, work, timeout=3600):
    """One foreground appliance per private disk and mode, without a shared remote socket."""
    disk = work / "disk.raw"
    if mode not in ("--rw", "--ro") or disk.is_symlink() or not disk.is_file():
        raise ValueError("expected regular raw system disk")
    start = time.monotonic()
    deadline = start + timeout
    args = ["guestfish", mode, "--format=raw", "-a", "disk.raw", "-i"]
    with subprocess.Popen(args, cwd=work, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          bufsize=0, start_new_session=True) as child:
        try:
            yield lambda commands: exchange(child, commands, deadline, timeout)
            child.stdin.close()
            if child.wait(timeout=max(0, deadline - time.monotonic())):
                raise subprocess.CalledProcessError(child.returncode, args)
        finally:
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            logging.getLogger(__name__).info("guestfish %s elapsed_ms=%d exit=%d", mode,
                                              (time.monotonic() - start) * 1000, child.returncode)


def regular(read, paths):
    if read("".join(f"is-file {path}\n" for path in paths)).splitlines() != ["true"] * len(paths):
        raise ValueError("expected regular guest files")


def check_files(output, modes):
    # lstatns is essential here. A checksum through a symlink can match, and
    # trying to checksum a FIFO can hang the whole packing job.
    fields = re.findall(r"^st_(mode|uid|gid):\s*([0-9]+)$", output, re.MULTILINE)
    expected = [(key, str(value)) for mode in modes for key, value in (
        ("mode", stat.S_IFREG | mode), ("uid", 0), ("gid", 0))]
    if fields != expected:
        raise ValueError("unexpected Native Runner file type, owner or permissions")


def check_driver(work, kernel, execute, read):
    modules = f"/lib/modules/{kernel}"

    regular(read, [f"{modules}/modules.dep", f"{modules}/modules.alias", f"/boot/config-{kernel}"])
    read(f"download {modules}/modules.dep host.dep\ndownload {modules}/modules.alias host.alias\n"
         f"download /boot/config-{kernel} host.config\n")
    config = (work / "host.config").read_text().splitlines()
    for key in ("CONFIG_KVM", "CONFIG_KVM_INTEL", "CONFIG_BLK_DEV_NVME"):
        if not any(f"{key}={mode}" in config for mode in ("m", "y")):
            raise ValueError("expected N4 host kernel support")
    if "CONFIG_GVE=y" in config:
        return
    deps = (work / "host.dep").read_text().splitlines()
    aliases = (work / "host.alias").read_text().splitlines()
    drivers = [d.partition(":")[0] for d in deps if d.startswith(DRIVER)]
    if ("CONFIG_GVE=m" not in config or len(drivers) != 1
            or not re.fullmatch(re.escape(DRIVER) + r"(?:\.(?:xz|gz|zst))?", drivers[0])
            or not any(re.fullmatch(r"alias pci:v00001AE0d00000042\S* gve", a) for a in aliases)):
        raise ValueError("missing gVNIC driver or module index")
    path = drivers[0]
    local = work / Path(path).name
    regular(read, [f"{modules}/{path}"])
    read(f"download {modules}/{path} {local.name}\n")
    # The exact disk and its modules are pinned by the trusted source hash.
    # Check module compatibility and signature metadata without loading it.
    info = execute("modinfo", local, stdout=subprocess.PIPE).stdout
    fields = dict((key, value.strip()) for key, sep, value in
                  (line.partition(":") for line in info.splitlines()) if sep)
    if (fields.get("name") != "gve" or fields.get("vermagic", "").split()[:1] != [kernel]
            or not fields.get("signer") or not fields.get("signature") or fields.get("sig_id") != "PKCS#7"):
        raise ValueError("unexpected gVNIC module version or signature")


def verify(work, execute, read):
    layout = read("mountpoints\n")
    parts = {mount: device for device, mount in re.findall(
        r"^(/dev/sda[1-9][0-9]*): (/|/boot|/boot/efi)$", layout, re.MULTILINE)}
    if not {"/", "/boot/efi"} <= parts.keys():
        raise ValueError("missing root or EFI partition")
    esp = parts["/boot/efi"].removeprefix("/dev/sda")
    regular(read, ["/boot/efi/EFI/BOOT/BOOTX64.EFI"])
    boot = read(f"part-get-parttype /dev/sda\npart-get-gpt-type /dev/sda {esp}\n"
                "file /boot/efi/EFI/BOOT/BOOTX64.EFI\n").splitlines()
    if (len(boot) != 3 or boot[0] != "gpt" or boot[1].lower() != ESP
            or "EFI application" not in boot[2] or "x86-64" not in boot[2]):
        raise ValueError("expected GPT and x86_64 EFI bootloader")
    # The offline builder supports a single installed boot kernel. Never
    # validate one kernel's modules while GRUB can choose a different one.
    kernel = re.fullmatch(r"/boot/vmlinuz-([0-9][a-zA-Z0-9.+_-]*)", read("glob-expand /boot/vmlinuz-*\n").strip())
    if not kernel:
        raise ValueError("expected exactly one boot kernel")
    regular(read, [kernel.group(0)])
    check_driver(work, kernel.group(1), execute, read)
    devices = [parts[key] for key in ("/", "/boot") if key in parts]
    read("umount-all\n")
    # Ubuntu 24.04 guestfish lacks forceno. Its forceall means yes to
    # repairs. Run the appliance's checker explicitly in forced read-only
    # mode after unmounting, and require a clean exit for every partition.
    for device in devices:
        if not read(FSCK.format(device)).rstrip().endswith("\nFSCK_CLEAN"):
            raise ValueError("read-only host filesystem check failed")
