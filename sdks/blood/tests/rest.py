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
    "status": "Running",
    "created_at": "2026-01-01T00:00:00Z",
    "updated_at": "2026-01-01T00:00:00Z",
    "cpus": 1,
    "memory_mib": 256,
}
CREATE = {"image": "alpine:3.19", "auto_delete": 1}
EXEC = {
    "sync": True,
    "command": "echo",
    "args": ["one two", "", "λ", "; true"],
    "timeout_seconds": 5.0,
    "max_output_bytes": 1024,
}
DEFAULT_EXEC = {"sync": True, "timeout_seconds": 30.0, "max_output_bytes": 1048576}
OUTPUT = {
    "exit_code": 7,
    "stdout": "λ\x00ok\n",
    "stderr": "warning\n",
    "stdout_truncated": True,
    "stderr_truncated": False,
    "error_message": "limited",
}
KEY = "fixture-credential"


def scenarios():
    # Each test gets its own base URL so tests may run in any order.
    return {
        "hosted": [
            ("POST /v1/region/team/boxes", CREATE, 201, BOX),
            ("GET /v1/config", {}, 200, {"capabilities": {"sync_exec_enabled": True}}),
            ("POST /v1/region/team/boxes/box-42/exec", EXEC, 200, OUTPUT),
            ("POST /v1/region/team/boxes/box-42/exec", {**DEFAULT_EXEC, "command": "missing"}, 422,
             {"code": "execution_failed", "message": f"server echoed {KEY}"}),
            ("POST /v1/region/team/boxes/box-42/exec", {**DEFAULT_EXEC, "command": "pwd"}, 200,
             {"exit_code": 0, "stdout": "/\n", "stderr": "",
              "stdout_truncated": False, "stderr_truncated": False}),
            ("POST /v1/region/team/boxes/box-42/stop", {}, 200, {**BOX, "status": "Stopped"}),
        ],
        "refused": [
            ("POST /v1/boxes", CREATE, 422,
             {"code": "image_pull_failed", "message": "image unavailable"}),
        ],
        "disabled": [
            ("POST /v1/boxes", CREATE, 201, BOX),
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
        for field, value in expected.items():
            if received.get(field) != value:
                self.server.errors.append(f"{actual} expected {field}={value!r}")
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
