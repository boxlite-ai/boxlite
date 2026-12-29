"""Exercise the appliance protocol with foreground processes and real OS pipes."""
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from release import host_disk


PROGRAM = """
import os
from pathlib import Path
import sys
import time

mode, *scope = sys.argv[1:]
if mode not in ("--rw", "--ro") or scope != ["--format=raw", "-a", "disk.raw", "-i"] or sys.stdin.isatty():
    raise SystemExit(9)
with Path("launches").open("a") as log:
    print(mode, os.getpid(), file=log)
for line in sys.stdin:
    op, *args = line.split()
    if op == "echo-daemon":
        print(args[0], flush=True)
    elif op == "exists":
        if args == ["/fail"]:
            raise SystemExit(1)
        if args == ["/hang"]:
            time.sleep(60)
        print("true", flush=True)
    elif op == "mountpoints":
        print(Path("disk.raw").read_text(), flush=True)
    elif op != "sync":
        raise SystemExit(2)
if Path("unclean").exists():
    raise SystemExit(3)
"""


class Appliance(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        script = self.root / "guestfish"
        script.write_text(f"#!{sys.executable}\n" + PROGRAM)
        script.chmod(0o700)
        self.enterContext(patch.dict(os.environ, PATH=str(self.root)))
        (self.root / "disk.raw").write_text("private disk")

    def test_two_distinct_processes_many_batches_and_pipe_backpressure(self):
        with host_disk.session("--rw", self.root, timeout=5) as write:
            self.assertEqual(write("sync"), "")
        with host_disk.session("--ro", self.root, timeout=5) as read:
            self.assertEqual(read("exists /file\n" * 20000), "true\n" * 20000)
            self.assertEqual(read("mountpoints"), "private disk\n")
        first, second = (self.root / "launches").read_text().splitlines()
        self.assertEqual(first.split()[0], "--rw")
        self.assertEqual(second.split()[0], "--ro")
        self.assertNotEqual(first.split()[1], second.split()[1])

    def test_parallel_sessions_never_share_handles(self):
        def check(index):
            work = self.root / str(index)
            work.mkdir()
            (work / "disk.raw").write_text(str(index))
            with host_disk.session("--ro", work, timeout=5) as read:
                return [read("mountpoints") for _ in range(3)]
        with ThreadPoolExecutor(2) as workers:
            self.assertEqual(list(workers.map(check, (1, 2))), [["1\n"] * 3, ["2\n"] * 3])

    def test_error_truncation_and_shutdown_failure_block_publication(self):
        with self.assertRaisesRegex(RuntimeError, "stopped"):
            with host_disk.session("--ro", self.root, timeout=5) as read:
                read("exists /ok\nexists /fail\nexists /later")
        (self.root / "unclean").touch()
        with self.assertRaises(subprocess.CalledProcessError):
            with host_disk.session("--rw", self.root, timeout=5) as write:
                write("sync")

    def test_timeout_reaps_the_appliance(self):
        with self.assertRaises(subprocess.TimeoutExpired):
            with host_disk.session("--ro", self.root, timeout=1) as read:
                read("exists /hang")
        pid = int((self.root / "launches").read_text().split()[1])
        with self.assertRaises(ChildProcessError):
            os.waitpid(pid, os.WNOHANG)

    def test_reject_guestfish_local_shell_syntax_and_special_disk_inputs(self):
        for command in ("exists /path | cat", "exists /path\n!id", "sh id", "-exists /file", "echo-daemon token"):
            with self.subTest(command=command), self.assertRaises(ValueError):
                with host_disk.session("--ro", self.root, timeout=5) as read:
                    read(command)
        disk = self.root / "disk.raw"
        disk.rename(self.root / "orig")
        disk.symlink_to("orig")
        with self.assertRaises(ValueError), host_disk.session("--ro", self.root):
            self.fail("opened symlink")
        disk.unlink()
        os.mkfifo(disk)
        with self.assertRaises(ValueError), host_disk.session("--ro", self.root):
            self.fail("opened FIFO")
