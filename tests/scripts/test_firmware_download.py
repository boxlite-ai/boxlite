"""Exercise release retries and checksum verification through the firmware build script."""

import hashlib
import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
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
            """fn main() -> std::io::Result<()> {
                let args: Vec<_> = std::env::args().collect();
                let Some(other_output) = args.get(5) else { return firmware::fetch(&args) };
                let mut other = args.clone();
                other[4] = other_output.clone();
                std::thread::scope(|scope| {
                    let peer = scope.spawn(|| firmware::fetch(&other));
                    firmware::fetch(&args).and(peer.join().unwrap())
                })
            }"""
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
                        "BOXLITE_CACHE": str(Path(tmp) / "cache"),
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
                self.assertEqual(list((Path(tmp) / "cache" / "firmware").iterdir()), [])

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

    def test_empty_and_unset_cache_use_the_caller_output(self):
        for value in (None, ""):
            with self.subTest(cache=value), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                source = root / "source"
                source.mkdir(mode=0o555)
                upstream = root / "upstream.tgz"
                upstream.write_bytes(self.archive)
                env = os.environ.copy()
                env.pop("BOXLITE_CACHE", None)
                if value is not None:
                    env["BOXLITE_CACHE"] = value
                archive = root / "output" / "firmware.tgz"
                try:
                    result = subprocess.run(
                        [self.build, upstream.as_uri(), self.digest, archive, archive.parent],
                        cwd=source, env=env, capture_output=True, timeout=20,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(list(source.iterdir()), [])
                    self.assertEqual(archive.read_bytes(), self.archive)
                    self.assertEqual((archive.parent / "kernel").read_bytes(), b"ok")
                finally:
                    source.chmod(0o755)

    def test_concurrent_builds_with_the_same_pid_publish_verified_firmware(self):
        # Both writers must finish checksumming before either can publish.
        verified = threading.Barrier(2, timeout=10)

        class BothVerified(BaseHTTPRequestHandler):
            def do_GET(self):
                verified.wait()
                self.send_response(204)
                self.end_headers()

            def log_message(self, *args):
                pass

        with (
            tempfile.TemporaryDirectory() as tmp,
            ThreadingHTTPServer(("127.0.0.1", 0), BothVerified) as server,
        ):
            root = Path(tmp)
            upstream = root / "release.tgz"
            upstream.write_bytes(self.archive)
            checksum = "shasum" if sys.platform == "darwin" else "sha256sum"
            checker = root / checksum
            checker.write_text('#!/bin/sh\n"$REAL_CHECKSUM" "$@" && curl -fsS "$BARRIER_URL"\n')
            checker.chmod(0o755)
            env = {
                **os.environ,
                "REAL_CHECKSUM": shutil.which(checksum),
                "PATH": tmp + os.pathsep + os.environ["PATH"],
                "BARRIER_URL": f"http://127.0.0.1:{server.server_port}/verified",
                "NO_PROXY": "127.0.0.1",
                "no_proxy": "127.0.0.1",
                "BOXLITE_CACHE": tmp,
            }
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                result = subprocess.run(
                    [
                        self.build, upstream.as_uri(), self.digest,
                        root / "input.tgz", root / "shim", root / "ffi",
                    ],
                    capture_output=True, env=env, timeout=20,
                )
            finally:
                server.shutdown()
                thread.join()
            self.assertEqual(result.returncode, 0, result.stderr)
            for output in ("shim", "ffi"):
                self.assertEqual((root / output / "kernel").read_bytes(), b"ok")
            cache = root / "firmware"
            self.assertEqual(list(cache.iterdir()), [cache / self.digest])
            self.assertEqual((cache / self.digest).read_bytes(), self.archive)

    def test_shared_firmware_survives_a_new_cargo_output_directory(self):
        self.check_cache_reuse("native")

    def test_cache_path_with_backslash(self):
        self.check_cache_reuse(r"cache\name")

    @unittest.skipUnless(sys.platform.startswith("linux"), "requires byte-oriented filenames")
    def test_cache_path_with_non_utf8_bytes(self):
        self.check_cache_reuse(os.fsdecode(b"cache-\xff"))

    def check_cache_reuse(self, cache_name):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            upstream = root / "upstream.tgz"
            upstream.write_bytes(self.archive)
            env = {**os.environ, "BOXLITE_CACHE": str(root / cache_name)}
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
