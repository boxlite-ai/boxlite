"""Exercise release retries and checksum verification through the firmware build script."""

import hashlib
import io
import os
import subprocess
import tarfile
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class FirmwareDownloadTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        cls.build = Path(tmp.name) / "fetch"
        wrapper = cls.build.with_suffix(".rs")
        source = ROOT / "src/deps/libkrun-sys/build.rs"
        wrapper.write_text(
            "mod num_cpus { pub fn get() -> usize { 1 } }\n"
            f'mod firmware {{ use super::num_cpus; include!(r#"{source}"#);\n'
            "pub fn fetch(a: &[String]) -> std::io::Result<()> {"
            "Fetcher::fetch(&a[1], &a[2], a[3].as_ref(), a[4].as_ref()) } }\n"
            "fn main() -> std::io::Result<()> { firmware::fetch(&std::env::args().collect::<Vec<_>>()) }"
        )
        subprocess.run(
            ["rustc", "--edition=2021", "-Awarnings", wrapper, "-o", cls.build],
            check=True,
        )
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            member = tarfile.TarInfo("kernel")
            member.size = 2
            archive.addfile(member, io.BytesIO(b"ok"))
        cls.archive = buffer.getvalue()
        cls.digest = hashlib.sha256(cls.archive).hexdigest()

    def check_transfer(self, failures, digest, requests, success, truncated=False):
        body = self.archive
        paths = []

        class Release(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                paths.append(self.path)
                if self.path == "/release":
                    self.send_response(302)
                    self.send_header("Location", "/asset")
                    self.end_headers()
                elif paths.count("/asset") <= failures:
                    if truncated:
                        self.send_response(200)
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body[:5])
                    else:
                        self.send_error(618)
                else:
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

        with (
            tempfile.TemporaryDirectory() as tmp,
            HTTPServer(("127.0.0.1", 0), Release) as server,
        ):
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            dest = Path(tmp) / "release.tgz"
            extracted = Path(tmp) / "out"
            try:
                result = subprocess.run(
                    [
                        self.build,
                        f"http://127.0.0.1:{server.server_port}/release",
                        digest,
                        dest,
                        extracted,
                    ],
                    check=False,
                    capture_output=True,
                    text=True,
                    timeout=30,
                    env={
                        **os.environ,
                        "NO_PROXY": "127.0.0.1",
                        "no_proxy": "127.0.0.1",
                    },
                )
            finally:
                server.shutdown()
                thread.join()
            self.assertEqual(paths, ["/release", "/asset"] * requests, result.stderr)
            self.assertEqual(result.returncode == 0, success, result.stderr)
            if success:
                self.assertEqual((extracted / "kernel").read_bytes(), b"ok")
            else:
                self.assertFalse(extracted.exists())
                self.assertFalse(dest.exists())

    def test_initial_success(self):
        self.check_transfer(0, self.digest, 1, True)

    def test_three_retries_recover_from_618(self):
        self.check_transfer(3, self.digest, 4, True)

    def test_persistent_618_stops_after_four_requests(self):
        self.check_transfer(4, self.digest, 4, False)

    def test_partial_transfer_is_replaced(self):
        self.check_transfer(1, self.digest, 2, True, truncated=True)

    def test_bad_checksum_stops_before_extraction(self):
        self.check_transfer(0, "0" * 64, 1, False)

    def test_shared_firmware_survives_a_new_cargo_output_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            upstream = root / "upstream.tgz"
            upstream.write_bytes(self.archive)
            env = {**os.environ, "BOXLITE_CACHE": str(root / "native")}
            for build in ("shim", "ffi"):
                output = root / build
                output.mkdir()
                result = subprocess.run(
                    [self.build, upstream.as_uri(), self.digest, output / "input.tgz", output],
                    capture_output=True, env=env, timeout=20,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((output / "kernel").read_bytes(), b"ok")
                upstream.unlink(missing_ok=True)


class GuestArchiveDownloadTest(unittest.TestCase):
    def test_unavailable_guest_dependencies_stop_after_four_attempts(self):
        commands = [
            ["scripts/build/build-libseccomp.sh", "x86_64-unknown-linux-musl"],
            ["scripts/util.sh", "--ensure-linux-headers", "x86_64"],
        ]
        for script, *args in commands:
            with self.subTest(script=script), tempfile.TemporaryDirectory() as tmp:
                tools = Path(tmp)
                for tool in ("gperf", "x86_64-linux-musl-gcc", "sleep"):
                    (tools / tool).symlink_to("/usr/bin/true")
                curl = tools / "curl"
                curl.write_text(
                    '#!/bin/sh\nprintf "request\\n" >> "$REQUEST_LOG"\nexit 22\n'
                )
                curl.chmod(0o755)
                log = tools / "requests"
                env = {
                    **os.environ,
                    "PATH": tmp + os.pathsep + os.environ["PATH"],
                    "REQUEST_LOG": str(log),
                    "BOXLITE_CACHE": str(tools / "cache"),
                }
                result = subprocess.run(
                    ["bash", ROOT / script, *args],
                    check=False,
                    capture_output=True,
                    env=env,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(len(log.read_text().splitlines()), 4, result.stderr)
                self.assertFalse((tools / "cache").exists())
