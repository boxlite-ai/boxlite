"""End-to-end full memory checkpoint export and cross-box restore via Python SDK.

Python's ``AdvancedBoxOptions`` does not yet expose ``kernel_path``, and Native
VMM cold boot requires an explicit ``advanced.kernel``. This test therefore
seeds the initial Native Box with ``boxlite create --vmm native --kernel ...``
in an isolated home directory (which persists ``advanced.vmm = Native`` and
``advanced.kernel`` and releases the flock on exit), then opens the same home
directory from the Python SDK with ``experimental_features="custom-kernel"`` to
drive start, live state setup, full memory export, import, restore, and
isolation checks.
"""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import platform
import shutil
import subprocess
import sys
from contextlib import suppress
from pathlib import Path

import pytest

NATIVE_MODULE_ABSENT = importlib.util.find_spec("boxlite.boxlite") is None
if not NATIVE_MODULE_ABSENT:
    import boxlite

pytestmark = [
    pytest.mark.integration,
    pytest.mark.asyncio,
    pytest.mark.skipif(
        NATIVE_MODULE_ABSENT,
        reason="boxlite.boxlite native extension module not built",
    ),
]

DISK_SENTINEL_PATH = "/var/tmp/ckpt_disk_sentinel"
RAM_MOUNT_PATH = "/dev/shm"
RAM_SENTINEL_PATH = "/dev/shm/ckpt_ram_sentinel"
PID_FILE = "/tmp/ckpt_pid"
TICK_FILE = "/tmp/ckpt_tick"
RESTORED_DISK_MARKER = "/var/tmp/ckpt_restored_only"
RESTORED_RAM_MARKER = "/dev/shm/ckpt_ram_restored_only"
SOURCE_DISK_MARKER = "/var/tmp/ckpt_source_only"
SOURCE_RAM_MARKER = "/dev/shm/ckpt_ram_source_only"

DISK_SENTINEL = "disk-sentinel-v1"
RAM_SENTINEL = "ram-sentinel-v1"

REPO_ROOT = Path(__file__).resolve().parents[3]


def _is_executable_file(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _find_boxlite_cli() -> Path | None:
    env_cli = os.environ.get("BOXLITE_CLI_BIN")
    candidates = [
        Path(env_cli) if env_cli else None,
        REPO_ROOT / "target" / "debug" / "boxlite",
        REPO_ROOT / "target" / "release" / "boxlite",
    ]
    for candidate in candidates:
        if candidate is not None and _is_executable_file(candidate):
            return candidate
    on_path = shutil.which("boxlite")
    if on_path:
        path = Path(on_path)
        if _is_executable_file(path):
            return path
    return None


def _require_native_checkpoint_env() -> tuple[Path, Path]:
    if sys.platform != "linux" or platform.machine() not in ("x86_64", "amd64"):
        pytest.skip(
            f"full memory checkpoint E2E requires Linux x86_64 "
            f"(got {sys.platform}/{platform.machine()})"
        )
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        pytest.skip("/dev/kvm is missing or not read/write accessible")
    kernel_env = os.environ.get("VMM_KERNEL")
    if not kernel_env:
        pytest.skip("VMM_KERNEL is not set")
    kernel_path = Path(kernel_env)
    if not kernel_path.is_file():
        pytest.skip(f"VMM_KERNEL does not exist or is not a file: {kernel_path}")
    cli_path = _find_boxlite_cli()
    if cli_path is None:
        pytest.skip(
            "boxlite CLI binary not found (checked BOXLITE_CLI_BIN, "
            "target/debug/boxlite, target/release/boxlite, and PATH)"
        )
    return cli_path, kernel_path


async def _collect_stream(stream) -> str:
    return "".join([chunk async for chunk in stream])


async def _shell_output(bx, script: str) -> str:
    execution = await bx.exec("sh", ["-c", script])
    stdout, stderr = await asyncio.gather(
        _collect_stream(execution.stdout()),
        _collect_stream(execution.stderr()),
    )
    result = await execution.wait()
    assert result.exit_code == 0, (
        f"script failed (exit {result.exit_code}): {script}\n"
        f"stdout: {stdout}\nstderr: {stderr}\nerror: {result.error_message}"
    )
    return stdout


def _worker_liveness_script(pid: int) -> str:
    return (
        f"stat_line=$(cat /proc/{pid}/stat) && "
        "state=${stat_line##*) } && "
        "state=${state%% *} && "
        'test -n "$state" && test "$state" != "Z" && '
        f"cmdline=$(tr '\\0' ' ' < /proc/{pid}/cmdline) && "
        f'case "$cmdline" in *{PID_FILE}*{TICK_FILE}*) printf \'%s\' "$state" ;; '
        '*) echo "unexpected cmdline: $cmdline"; exit 1 ;; esac'
    )


def _seed_native_box(
    cli_path: Path,
    home_dir: Path,
    kernel_path: Path,
    name: str,
    config_path: Path | None,
) -> None:
    cmd = [str(cli_path), "--home", str(home_dir)]
    if config_path is not None:
        cmd.extend(["--config", str(config_path)])
    cmd.extend(
        [
            "create",
            "--vmm",
            "native",
            "--kernel",
            str(kernel_path),
            "--name",
            name,
            "alpine:latest",
        ]
    )
    env = os.environ.copy()
    env["BOXLITE_EXPERIMENTAL"] = "custom-kernel"
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, check=False)
    assert proc.returncode == 0, (
        f"boxlite create failed (exit {proc.returncode}): {cmd}\n"
        f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
    )


async def test_full_checkpoint_export_and_cross_box_restore(
    tmp_path: Path, test_registries
):
    cli_path, kernel_path = _require_native_checkpoint_env()

    home_dir = tmp_path.resolve() / "home"
    home_dir.mkdir(parents=True, exist_ok=True)
    export_dir = tmp_path.resolve() / "export"
    export_dir.mkdir(parents=True, exist_ok=True)

    config_path: Path | None = None
    local_registry = os.environ.get("BOXLITE_TEST_REGISTRY")
    if local_registry:
        config_path = tmp_path.resolve() / "config.json"
        config_path.write_text(
            json.dumps(
                {
                    "image_registries": [
                        {"host": local_registry, "transport": "http", "search": True}
                    ]
                }
            ),
            encoding="utf-8",
        )

    _seed_native_box(cli_path, home_dir, kernel_path, "source-box", config_path)

    runtime = boxlite.Boxlite(
        boxlite.Options(home_dir=str(home_dir), image_registries=test_registries),
        experimental_features="custom-kernel",
    )
    source = None
    restored = None
    try:
        # 1. Open and start the seeded Native VMM source box.
        source = await runtime.get("source-box")
        assert source is not None, "seeded source-box must exist in shared home"
        await source.start()
        source_info = await source.info()
        assert source_info.state.status == "running"
        assert source_info.state.running is True
        if source_info.vmm is not None:
            assert source_info.vmm == "native"

        # 2. Confirm /dev/shm is tmpfs and establish disk, RAM, and live tick state.
        ram_mount_check = (
            "found=0; "
            "while read -r _ mnt fstype _; do "
            f'  if [ "$mnt" = "{RAM_MOUNT_PATH}" ] && [ "$fstype" = "tmpfs" ]; then '
            "    found=1; break; "
            "  fi; "
            "done < /proc/mounts; "
            'test "$found" -eq 1'
        )
        await _shell_output(source, ram_mount_check)

        setup_script = (
            f"printf '%s' '{DISK_SENTINEL}' > {DISK_SENTINEL_PATH} && sync && "
            f"printf '%s' '{RAM_SENTINEL}' > {RAM_SENTINEL_PATH} && "
            f"sh -c 'echo $$ > {PID_FILE}; i=0; while true; do "
            f'i=$((i+1)); echo "$i" > {TICK_FILE}.tmp && mv {TICK_FILE}.tmp {TICK_FILE}; '
            "sleep 0.2; done' "
            "</dev/null >/dev/null 2>&1 &"
        )
        await _shell_output(source, setup_script)

        wait_script = (
            'i=0; while [ "$i" -lt 50 ]; do '
            f"  if [ -s {PID_FILE} ] && [ -s {TICK_FILE} ]; then "
            f"    pid=$(cat {PID_FILE}); tick=$(cat {TICK_FILE}); "
            '    if [ -d "/proc/$pid" ] && [ "$tick" -ge 2 ]; then '
            '      printf \'%s %s\' "$pid" "$tick"; exit 0; '
            "    fi; "
            "  fi; "
            "  i=$((i+1)); sleep 0.1; "
            "done; "
            "exit 1"
        )
        snapshot_state = await _shell_output(source, wait_script)
        pid_str, tick_str = snapshot_state.split()
        src_pid = int(pid_str)
        tick_before_export = int(tick_str)
        assert tick_before_export >= 2

        src_state = (
            await _shell_output(source, _worker_liveness_script(src_pid))
        ).strip()
        assert src_state != "Z", "source worker must not be a zombie"

        # 3. Export a full memory checkpoint while source keeps running.
        archive_path = await source.export(
            options=boxlite.ExportOptions(include_memory=True),
            dest=str(export_dir),
        )
        archive = Path(archive_path)
        assert archive.is_file(), f"archive must exist: {archive}"
        assert archive.stat().st_size > 0, f"archive must be non-empty: {archive}"
        assert archive.suffix == ".boxlite", f"unexpected archive extension: {archive}"

        source_after_export = await source.info()
        assert source_after_export.state.status == "running"
        src_state_after = (
            await _shell_output(source, _worker_liveness_script(src_pid))
        ).strip()
        assert src_state_after != "Z", "source worker must stay alive after export"

        # 4. Import into a new box and start it from the memory checkpoint.
        restored = await runtime.import_box(archive_path, name="restored-box")
        assert restored.id != source.id
        await restored.start()
        restored_info = await restored.info()
        assert restored_info.name == "restored-box"
        assert restored_info.state.status == "running"
        assert restored_info.state.running is True

        # 5. Verify live PID, RAM/disk sentinels, and post-restore tick advancement.
        restored_state = (
            await _shell_output(restored, _worker_liveness_script(src_pid))
        ).strip()
        assert restored_state != "Z", "restored worker must not be a zombie"
        restored_pid = int((await _shell_output(restored, f"cat {PID_FILE}")).strip())
        assert restored_pid == src_pid

        assert await _shell_output(restored, f"cat {RAM_SENTINEL_PATH}") == RAM_SENTINEL
        assert (
            await _shell_output(restored, f"cat {DISK_SENTINEL_PATH}") == DISK_SENTINEL
        )

        post_restore_tick_base = int(
            (await _shell_output(restored, f"cat {TICK_FILE}")).strip()
        )
        assert post_restore_tick_base >= tick_before_export

        tick_advance_script = (
            'i=0; while [ "$i" -lt 50 ]; do '
            f"  tick=$(cat {TICK_FILE}); "
            f'  if [ "$tick" -gt {post_restore_tick_base} ]; then '
            "    printf '%s' \"$tick\"; exit 0; "
            "  fi; "
            "  i=$((i+1)); sleep 0.1; "
            "done; "
            "exit 1"
        )
        tick_after_restore = int(
            (await _shell_output(restored, tick_advance_script)).strip()
        )
        assert tick_after_restore > post_restore_tick_base

        # 6. Verify bidirectional disk and RAM isolation between source and restored.
        await _shell_output(
            restored,
            f"printf 'restored-only' > {RESTORED_DISK_MARKER} && sync && "
            f"printf 'restored-only' > {RESTORED_RAM_MARKER}",
        )
        source_isolation = await _shell_output(
            source,
            f"test ! -e {RESTORED_DISK_MARKER} && "
            f"test ! -e {RESTORED_RAM_MARKER} && "
            f"cat {DISK_SENTINEL_PATH}",
        )
        assert source_isolation == DISK_SENTINEL

        await _shell_output(
            source,
            f"printf 'source-only' > {SOURCE_DISK_MARKER} && sync && "
            f"printf 'source-only' > {SOURCE_RAM_MARKER}",
        )
        restored_isolation = await _shell_output(
            restored,
            f"test ! -e {SOURCE_DISK_MARKER} && "
            f"test ! -e {SOURCE_RAM_MARKER} && "
            f"cat {DISK_SENTINEL_PATH}",
        )
        assert restored_isolation == DISK_SENTINEL
    finally:
        for bx in (restored, source):
            if bx is not None:
                with suppress(Exception):
                    await bx.stop()
                with suppress(Exception):
                    await runtime.remove(bx.id, force=True)
        with suppress(Exception):
            await runtime.shutdown()
