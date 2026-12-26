"""Native OS policies with the release engine, a writable SQLite WAL and fake systemd."""
from copy import deepcopy
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
import unittest

from release import images
from release.discovery import Blocked, discover
from release.osconfig import policy
from release.rollout import Rollout
from test_rollout import OLD, NEW, Platform, disk_page, vm

PIN = "d" * 64


def native(target):
    copy = deepcopy(target)
    copy["runner"]["native_sha256"] = PIN
    return copy


def scripts(body):
    return body["osPolicies"][0]["resourceGroups"][0]["resources"][0]["exec"]


class NativeRollout(unittest.TestCase):
    def setUp(self):
        self.platform = Platform()
        for vm in self.platform.nodes:
            vm["metadata"] = dict(items=[dict(key="boxlite-native-sha256", value=PIN),
                                         dict(key="startup-script", value="must-never-be-recorded")])
        self.path = Path(self.enterContext(TemporaryDirectory())) / "release.json"
        self.old, self.new = native(OLD), native(NEW)

    def job(self):
        return Rollout(self.platform, self.path, self.old, self.new, {}, self.platform)

    def test_both_directions_pin_host_files_and_exact_source(self):
        self.assertEqual(self.job().run(defer_resume=True), "PAUSED")
        self.assertEqual(self.job().run("rollback"), "ROLLED_BACK")
        self.assertEqual(len(self.platform.sent), 6)
        for index, (_, _, body) in enumerate(self.platform.sent):
            commands = scripts(body)
            self.assertIn(PIN, commands["validate"]["script"])
            source = OLD if index < 3 else NEW
            self.assertIn(PIN + " " + source["runner"]["binary_digest"], commands["enforce"]["script"])
        self.assertNotIn("must-never-be-recorded", self.path.read_text())

    def test_reject_cross_channel_or_changed_runtime_before_pause(self):
        for previous, candidate in [(OLD, self.new), (self.new, OLD), (self.new, dict(self.old, tag="mock-a"))]:
            with self.assertRaises(Blocked):
                Rollout(self.platform, self.path, previous, candidate, {}, self.platform).run()
        for bad in ("f" * 64, None, 1, "X" * 64):
            self.new["runner"]["native_sha256"] = bad
            with self.assertRaises(Blocked):
                self.job().run()
        self.assertFalse(self.platform.events)

    def test_ambiguous_host_metadata_blocks_even_when_binary_already_matches(self):
        node = self.platform.nodes[0]
        self.platform.machines[node["id"]]["digest"] = self.new["runner"]["binary_digest"]
        for items in ([], [dict(key="boxlite-native-sha256", value="e"*64)], node["metadata"]["items"] * 2):
            node["metadata"]["items"] = items
            with self.assertRaises(Blocked):
                self.job().run()
        self.assertFalse(self.platform.events)

    def test_metadata_lookups_are_scoped_batched_and_recheck_ownership(self):
        nodes = [vm(i) for i in range(1, 102)]
        sibling = vm(102)
        sibling["labels"]["boxlite-stage"] = "stage"
        queries = []

        def get(path, **params):
            if path.endswith("/disks"):
                return disk_page(nodes)
            if "/regions/" in path:
                return dict(zones=[nodes[0]["zone"]])
            if "metadata" not in params["fields"]:
                self.assertNotIn("filter", params)
                return dict(items=[*nodes, sibling])
            selector = params["filter"]
            self.assertNotIn(sibling["name"], selector)
            selected = [deepcopy(node) for node in nodes if f'(name = "{node["name"]}")' in selector]
            queries.append(len(selected))
            if mutation == "missing":
                selected.pop()
            elif mutation == "id":
                selected[0]["id"] = "200"
            elif mutation == "zone":
                selected[0]["zone"] += "-other"
            elif mutation == "label":
                selected[0]["labels"]["boxlite-stage"] = "stage"
            return dict(items=selected)

        mutation = None
        self.assertEqual(len(discover(get, "p", "us-east5", "dev")), 101)
        self.assertEqual(queries, [50, 50, 1])
        for mutation in ("missing", "id", "zone", "label"):
            with self.assertRaises(Blocked):
                discover(get, "p", "us-east5", "dev")

    def test_unrecognized_binary_cannot_trigger_rollback(self):
        self.platform.fault = "digest"
        with self.assertRaisesRegex(Blocked, "Timed out"):
            self.job().run()
        self.platform.fault = ""
        with self.assertRaisesRegex(Blocked, "Unknown native executable"):
            self.job().run("rollback")
        self.assertEqual(len(self.platform.sent), 1)
        self.assertTrue(self.platform.machines["11"]["draining"])


class NativeInstaller(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.bin = self.work / "bin"
        self.bin.mkdir()
        exe = self.bin / "runner-next"
        exe.write_bytes(b"old")
        (self.work / "exe").write_bytes(exe.read_bytes())
        self.env = dict(PATH=f"{self.bin}:" + os.environ["PATH"])
        self.tool("systemctl", """case "$1" in
  show) echo 42 ;;
  is-active) exit 0 ;;
  is-failed) test -f failed ;;
  restart)
    echo restarting >> restarts
    if [ -e interrupt ]; then rm interrupt; exit 1; fi
    cp bin/runner-next exe ;;
  *) exit 2 ;;
esac""")
        self.tool("curl", """case "$*" in
  *metadata.google.internal*) echo '{"access_token":"test"}' ;;
  *storage.googleapis.com*)
    cat >/dev/null
    while [ "$1" != "-o" ]; do shift; done
    cp payload.tar.gz "$2" ;;
  *) exit 2 ;;
esac""")
        self.tool("flock", 'test "$1" = "-w"')
        if not shutil.which("sha256sum"):
            self.tool("sha256sum", 'exec shasum -a 256 "$@"')
        (self.bin / "native_boot.py").write_text(
            'import sys, pathlib\n'
            'if sys.argv[1:] != ["--verify-runtime"] or pathlib.Path("drift").exists(): sys.exit(1)\n')
        (self.work / "native.json").write_text('{"journal":3}')
        self.db = sqlite3.connect(self.work / "runner.sqlite")
        self.addCleanup(self.db.close)
        self.db.execute("PRAGMA journal_mode=WAL")
        schema = images.APPS / "runner/src/next/store/schema.sql"
        self.db.executescript(schema.read_text())
        self.db.execute("""INSERT INTO host_meta
            (id,schema_version,runner_id,runner_process_id,boot_seq,control_version,draining,stream_epoch,created_at_ms)
            VALUES(1,3,'runner','incarnation',8,42,1,1,1)""")
        self.db.commit()
        program = self.work / "new"
        program.write_bytes(b"new")
        archive = self.work / "payload.tar.gz"
        images.package(program, archive)
        target = dict(NEW["runner"], package_sha256=images.digest(archive),
                      binary_digest=images.verify(archive, program),
                      native_sha256=images.digest(self.work / "native.json"))
        host = dict(runner_id="runner", runner_process_id="incarnation", boot_seq="8", control_rev="42",
                    binary_digest="sha256:" + images.digest(exe))
        groups = [dict(labels=Platform().nodes[0]["labels"])]
        commands = scripts(policy(target, groups, 300, stopped={"100": host}))
        script = (images.SOURCE.parent / "scripts/install-runner-next").read_text()
        (self.bin / "install-runner-next").write_text(self.local(script))
        (self.bin / "install-runner-next").chmod(0o700)
        self.enforce = self.local(commands["enforce"]["script"])
        self.validate = self.local(commands["validate"]["script"])

    @staticmethod
    def local(script):
        return (script.replace("/opt/boxlite/", "./").replace("/var/lib/boxlite/", "./")
                .replace("/run/lock/", "./").replace("/proc/$pid/exe", "exe"))

    def tool(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o700)

    def check(self, script, expected):
        result = subprocess.run(["sh", "-c", script], cwd=self.work, env=self.env,
                                text=True, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, expected, result.stderr + result.stdout)

    def test_upgrade_and_delayed_replay(self):
        self.check(self.validate, 101)
        self.check(self.enforce, 100)
        self.check(self.validate, 100)
        self.assertEqual((self.bin / "runner-next.previous").read_bytes(), b"old")
        self.assertEqual((self.work / "exe").read_bytes(), b"new")
        self.check(self.enforce, 1)
        self.assertEqual((self.work / "restarts").read_text().splitlines(), ["restarting"])
        (self.work / "drift").touch()
        self.check(self.validate, 1)

    def test_reject_stale_stop_runtime_and_wrong_running_program(self):
        for change in ("draining=0", "retiring=1", "schema_version=2", "boot_seq=9",
                       "runner_process_id='restarted'", "control_version=43", "runner_id='other'"):
            self.db.execute(f"UPDATE host_meta SET {change}")
            self.db.commit()
            self.check(self.enforce, 1)
            self.db.execute("""UPDATE host_meta SET draining=1, retiring=0, schema_version=3,
                boot_seq=8, runner_process_id='incarnation', control_version=42, runner_id='runner'""")
            self.db.commit()
        (self.work / "drift").touch()
        self.check(self.enforce, 1)
        (self.work / "drift").unlink()
        (self.work / "exe").write_bytes(b"unrelated")
        self.check(self.enforce, 1)
        self.assertFalse((self.work / "restarts").exists())
        self.assertEqual((self.bin / "runner-next").read_bytes(), b"old")

    def test_failed_start_restores_known_binary_but_uncertain_restart_does_not(self):
        for confirmed in (True, False):
            (self.work / "interrupt").touch()
            if confirmed:
                (self.work / "failed").touch()
            self.check(self.enforce, 1)
            self.assertEqual((self.bin / "runner-next").read_bytes(), b"old" if confirmed else b"new")
            self.assertEqual(len((self.work / "restarts").read_text().splitlines()), 2 if confirmed else 3)
            (self.work / "failed").unlink(missing_ok=True)
