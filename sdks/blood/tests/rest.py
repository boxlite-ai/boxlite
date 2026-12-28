"""Run the native Blood tests against a private, scripted BoxLite server."""

import json
import os
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread


BOX = {
    "box_id": "box-42",
    "image": "alpine:3.19",
    "status": "running",
    "created_at": "2026-01-01T00:00:00Z",
    "updated_at": "2026-01-01T00:00:00Z",
    "cpus": 1,
    "memory_mib": 256,
}
CREATE = {"image": "alpine:3.19", "auto_delete": 1}
START = ("POST /v1/boxes", CREATE, 201, BOX)
STOP = ("POST /v1/boxes/box-42/stop", {}, 200, {**BOX, "status": "stopped"})
CONFIG = ("GET /v1/config", {}, 200, {"capabilities": {"sync_exec_enabled": True}})
EXEC = "POST /v1/boxes/box-42/exec"
DEFAULT_EXEC = {"sync": True, "tty": False, "timeout_seconds": 30.0, "max_output_bytes": 1048576}
SUCCESS = {
    "exit_code": 0, "stdout": "", "stderr": "",
    "stdout_truncated": False, "stderr_truncated": False, "error_message": None,
}
OUTPUT = {
    "exit_code": 7,
    "stdout": "λ\x00ok\n",
    "stderr": "warning\n",
    "stdout_truncated": True,
    "stderr_truncated": False,
    "error_message": "limited",
}
KEY = "fixture-credential"


def cpu_steps():
    for cpus in (None, 2, 0.125, 1.5):
        body = {**CREATE, "memory_mib": 512}
        if cpus is not None:
            body["cpus"] = cpus
        info = {**BOX, "memory_mib": 512, "cpus": cpus or 1}
        yield ("POST /v1/boxes", body, 201, info)
        yield ("GET /v1/boxes/box-42", {}, 200, info)
        yield ("POST /v1/boxes/box-42/stop", {}, 200, {**info, "status": "stopped"})


def scenarios():
    # Each test gets its own base URL so tests may run in any order.
    return {
        "hosted": [
            ("POST /v1/region/team/boxes", CREATE, 201, BOX),
            CONFIG,
            ("POST /v1/region/team/boxes/box-42/exec",
             {**DEFAULT_EXEC, "command": "echo", "args": ["one two", "", "λ", "; true"],
              "timeout_seconds": 5.0, "max_output_bytes": 1024}, 200, OUTPUT),
            ("POST /v1/region/team/boxes/box-42/exec", {**DEFAULT_EXEC, "command": "missing"}, 422,
             {"code": "execution_failed", "message": f"server echoed {KEY}"}),
            ("POST /v1/region/team/boxes/box-42/exec", {**DEFAULT_EXEC, "command": "pwd"}, 200,
             {**SUCCESS, "stdout": "/\n"}),
            ("POST /v1/region/team/boxes/box-42/stop", {}, 200, {**BOX, "status": "stopped"}),
        ],
        "cpus": list(cpu_steps()),
        "validation": [START, STOP],
        "process": [
            ("POST /v1/boxes",
             {**CREATE, "env": {"BASE": "one two", "EMPTY": ""}, "user": "1001",
              "working_dir": "/work", "entrypoint": ["/bin/sh", "-c"],
              "cmd": ["echo ready", "two words"]}, 201, BOX),
            CONFIG,
            ("GET /v1/config", {}, 200, {"capabilities": {"exec_user_enabled": True}}),
            (EXEC, {**DEFAULT_EXEC, "command": "echo", "args": ["hello"], "env": {"K": "V"},
                    "working_dir": "/tmp", "user": "1000:1000", "timeout_seconds": 1.5,
                    "max_output_bytes": 2048}, 200, {**SUCCESS, "stdout": "hello\n"}),
            ("GET /v1/boxes/box-42/metrics", {}, 200,
             {"commands_executed_total": 17, "exec_errors_total": 3,
              "cpu_percent": 12.5, "memory_bytes": 16777216}),
            # The server withdraws per-exec user support before the next command.
            ("GET /v1/config", {}, 200, {"capabilities": {"exec_user_enabled": False}}),
            STOP,
        ],
        "sync": [
            START,
            CONFIG,
            (EXEC, {**DEFAULT_EXEC, "command": "sh", "args": ["-c", "exit 42"]}, 200,
             {"exit_code": 42, "stdout": "partial", "stderr": "err", "stdout_truncated": True,
              "stderr_truncated": True, "error_message": "output truncated"}),
            (EXEC, {**DEFAULT_EXEC, "command": "sleep", "args": ["10"]}, 408,
             {"error": {"message": "execution timed out", "type": "TimeoutError", "code": "timeout"}}),
            (EXEC, {**DEFAULT_EXEC, "command": "true"}, 201, {"execution_id": "exec-legacy-1"}),
            (EXEC, {**DEFAULT_EXEC, "command": "true", "timeout_seconds": 0.1,
                    "max_output_bytes": 1024}, 200, SUCCESS),
            (EXEC, {**DEFAULT_EXEC, "command": "true", "timeout_seconds": 300.0,
                    "max_output_bytes": 10485760}, 200, SUCCESS),
            STOP,
        ],
        "refused": [
            ("POST /v1/boxes", CREATE, 422,
             {"code": "image_pull_failed", "message": "image unavailable"}),
        ],
        "disabled": [
            START,
            ("GET /v1/config", {}, 200, {"capabilities": {"sync_exec_enabled": False}}),
            ("POST /v1/boxes/box-42/stop", {}, 409,
             {"code": "invalid_state", "message": "stop refused"}),
        ],
    }


class BoxServer(BaseHTTPRequestHandler):
    timeout = 5

    def respond(self):
        scenario, _, route = self.path[1:].partition("/")
        steps = self.server.remaining.get(scenario)
        actual = f"{self.command} /{route}"
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        auth = f"Bearer {KEY}" if scenario == "hosted" else None
        if not steps or steps[0][0] != actual:
            self.server.errors.append(f"unexpected request {self.command} {self.path}")
            self.send_error(400)
            return

        _, expected, status, response = steps.pop(0)
        if self.headers.get("Authorization") != auth or KEY.encode() in body:
            self.server.errors.append(f"incorrect credential routing on {actual}")
        received = json.loads(body or b"{}")
        if route.endswith("/boxes"):
            if self.headers.get("Content-Type") != "application/json":
                self.server.errors.append(f"{scenario} expected a JSON create request")
            # The runtime supplies the default network and detach policy.
            received.pop("network", None)
            received.pop("detach", None)
            if type(received.get("cpus")) is not type(expected.get("cpus")):
                self.server.errors.append(f"{scenario} wrong JSON type for cpus")
        if received != expected:
            self.server.errors.append(f"{scenario} {actual} expected {expected!r}, got {received!r}")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(response).encode())

    do_GET = do_POST = respond

    def log_message(self, *args):
        pass


def main():
    with HTTPServer(("127.0.0.1", 0), BoxServer) as server:
        server.remaining = scenarios()
        server.errors = []
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            env = dict(
                os.environ,
                BOXLITE_TEST_PORT=str(server.server_port),
                BOXLITE_TELEMETRY="off",
                BLOOD_NO_VERDICT_CACHE="1",
                NO_PROXY="127.0.0.1",
                no_proxy="127.0.0.1",
            )
            # macOS strips DYLD_LIBRARY_PATH when a system executable launches Python.
            if sys.platform == "darwin" and "LIBRARY_PATH" in env:
                env.setdefault("DYLD_LIBRARY_PATH", env["LIBRARY_PATH"])
            run = subprocess.run(
                ["blood", "test", "--engine", "native", "--tag", "rest", "--timeout", "60"],
                env=env,
                timeout=120,
            )
        finally:
            server.shutdown()
            thread.join()
        for scenario, steps in server.remaining.items():
            if steps:
                server.errors.append(f"{scenario} missing {[step[0] for step in steps]}")
        if server.errors:
            raise SystemExit("\n".join(server.errors))
        run.check_returncode()


if __name__ == "__main__":
    main()
