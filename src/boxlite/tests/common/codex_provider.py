"""Offline Responses provider for the real Codex VM integration test."""

import json
import time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from uuid import uuid4


# Prompts that make the model ask for one shell command.
CONNECT = 'import socket; socket.create_connection(("127.0.0.1", 48199), 5); print("reached")'
COMMANDS = {
    "run-shell": "echo $((6 * 7))",
    "fail-shell": "echo $((6 * 7)); exit 3",
    "denied-shell": f"python3 -c '{CONNECT}'; echo 'Permission denied'; exit 1",
}


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path != "/v1/responses" or self.headers.get("Authorization") != "Bearer synthetic":
            self.send_error(400)
            return
        request = json.loads(body)
        latest = json.dumps(request["input"][-1])
        if "refuse-turn" in latest:
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        response = {"id": "resp_" + uuid4().hex, "status": "in_progress", "output": []}
        self.emit("response.created", response=response)
        for prompt, command in COMMANDS.items():
            if prompt in latest:
                self.call_shell(request, response, command)
                return
        answer = ["STEERED"] if b"change-to-steered" in body else ["BOX_", "OK"]
        gate = None
        if b"hold-for-interrupt" in body:
            gate = Path("/tmp/release-interrupt")
        elif b"hold-for-steer" in body and b"change-to-steered" not in body:
            gate = Path("/tmp/release-steer")
        for index, (phase, pieces) in enumerate(
            [("commentary", ["Working"]), ("final_answer", answer)]
        ):
            item = dict(id="msg_" + uuid4().hex, type="message", role="assistant",
                        phase=phase, content=[], status="in_progress")
            self.emit("response.output_item.added", output_index=index, item=item)
            for piece in pieces:
                self.emit("response.output_text.delta", item_id=item["id"],
                          output_index=index, content_index=0, delta=piece)
            if index == 0 and gate:
                for _ in range(600):
                    if gate.exists():
                        break
                    time.sleep(0.05)
                else:
                    return
            item.update(status="completed", content=[
                dict(type="output_text", text="".join(pieces), annotations=[])
            ])
            self.emit("response.output_item.done", output_index=index, item=item)
            response["output"].append(item)
        response["status"] = "completed"
        self.emit("response.completed", response=response)

    def call_shell(self, request, response, command):
        """Ask for one command through whichever shell tool Codex offers."""
        names = [tool.get("name") for tool in request["tools"]]
        arguments = {"exec_command": {"cmd": command}, "shell_command": {"command": command}}
        name = next(name for name in arguments if name in names)
        item = dict(id="fc_" + uuid4().hex, type="function_call", name=name, call_id="call_" + uuid4().hex,
                    arguments=json.dumps(arguments[name]), status="completed")
        self.emit("response.output_item.added", output_index=0, item=item)
        self.emit("response.output_item.done", output_index=0, item=item)
        response.update(status="completed", output=[item])
        self.emit("response.completed", response=response)

    def emit(self, kind, **data):
        payload = json.dumps(dict(type=kind, **data))
        self.wfile.write(f"event: {kind}\ndata: {payload}\n\n".encode())
        self.wfile.flush()


ThreadingHTTPServer(("127.0.0.1", 48199), Provider).serve_forever()
