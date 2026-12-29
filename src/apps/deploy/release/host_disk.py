"""Read-only acceptance of the pinned Ubuntu x86_64 host disk for N4."""
from pathlib import Path
import re
import stat
import subprocess

ESP = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
DRIVER = "kernel/drivers/net/ethernet/google/gve/gve.ko"


def check_files(output, modes):
    # lstatns is essential here. A checksum through a symlink can match, and
    # trying to checksum a FIFO can hang the whole packing job.
    fields = re.findall(r"^st_(mode|uid|gid):\s*([0-9]+)$", output, re.MULTILINE)
    expected = [(key, str(value)) for mode in modes for key, value in (
        ("mode", stat.S_IFREG | mode), ("uid", 0), ("gid", 0))]
    if fields != expected:
        raise ValueError("unexpected Native Runner file type, owner or permissions")


def check_driver(work, kernel, execute):
    modules = f"/lib/modules/{kernel}"

    def disk(commands):
        return execute("guestfish", "--ro", "-a", "disk.raw", "-i", cwd=work,
                       input=commands, stdout=subprocess.PIPE).stdout

    disk(f"download {modules}/modules.dep host.dep\ndownload {modules}/modules.alias host.alias\n"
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
    disk(f"download {modules}/{path} {local.name}\n")
    # The exact disk and its modules are pinned by the trusted source hash.
    # Check module compatibility and signature metadata without loading it.
    info = execute("modinfo", local, stdout=subprocess.PIPE).stdout
    fields = dict((key, value.strip()) for key, sep, value in
                  (line.partition(":") for line in info.splitlines()) if sep)
    if (fields.get("name") != "gve" or fields.get("vermagic", "").split()[:1] != [kernel]
            or not fields.get("signer") or not fields.get("signature") or fields.get("sig_id") != "PKCS#7"):
        raise ValueError("unexpected gVNIC module version or signature")


def verify(work, execute):
    def read(commands):
        return execute("guestfish", "--ro", "-a", "disk.raw", "-i", cwd=work,
                       input=commands, stdout=subprocess.PIPE).stdout.strip()

    layout = read("mountpoints\n")
    parts = {mount: device for device, mount in re.findall(
        r"^(/dev/sda[1-9][0-9]*): (/|/boot|/boot/efi)$", layout, re.MULTILINE)}
    if not {"/", "/boot/efi"} <= parts.keys():
        raise ValueError("missing root or EFI partition")
    esp = parts["/boot/efi"].removeprefix("/dev/sda")
    boot = read(f"part-get-parttype /dev/sda\npart-get-gpt-type /dev/sda {esp}\n"
                "file /boot/efi/EFI/BOOT/BOOTX64.EFI\n").splitlines()
    if (len(boot) != 3 or boot[0] != "gpt" or boot[1].lower() != ESP
            or "EFI application" not in boot[2] or "x86-64" not in boot[2]):
        raise ValueError("expected GPT and x86_64 EFI bootloader")
    # The offline builder supports a single installed boot kernel. Never
    # validate one kernel's modules while GRUB can choose a different one.
    kernel = re.fullmatch(r"/boot/vmlinuz-([0-9][a-zA-Z0-9.+_-]*)", read("glob-expand /boot/vmlinuz-*\n"))
    if not kernel:
        raise ValueError("expected exactly one boot kernel")
    check_driver(work, kernel.group(1), execute)
    devices = [parts[key] for key in ("/", "/boot") if key in parts]
    read("umount-all\n" + "".join(f"e2fsck {dev} forceall:true forceno:true\n" for dev in devices))
