"""A Messages stream served only on the test Box's loopback interface."""
import http.server
import json
import time

from pathlib import Path


class Provider(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path == "/v1/models"
        assert self.headers["Authorization"] == "Bearer synthetic"
        self.send_response(200)
        self.send_header("x-boxlite-quota-reset", str(self.server.reset))
        self.end_headers()
        self.server.checked = True

    def quota(self, messages):
        # Refuse the request containing the approved Write's result. The CLI
        # must wait, then send the same history without rerunning the Write.
        file = Path("/workspace/test1")
        if hasattr(self.server, "reset"):
            if (self.server.checked and time.time() >= self.server.reset and
                    self.server.accepted == (messages, file.stat().st_mtime_ns)):
                return False
            self.send_error(403)
            return True
        self.server.reset = int(time.time()) + 4
        self.server.accepted = messages, file.stat().st_mtime_ns
        self.server.checked = False
        self.send_response(429)
        self.send_header("content-type", "application/json")
        self.send_header("anthropic-ratelimit-unified-status", "rejected")
        self.send_header("anthropic-ratelimit-unified-representative-claim", "five_hour")
        self.send_header("anthropic-ratelimit-unified-reset", str(self.server.reset))
        self.end_headers()
        self.wfile.write(b'{"type":"error","error":{"type":"rate_limit_error","message":"Usage limit"}}')
        return True

    def do_POST(self):
        assert self.path.split("?")[0] == "/v1/messages"
        assert self.headers["Authorization"] == "Bearer synthetic"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        count = len(body["messages"])
        # Each turn includes a Write, its result, and an answer. The fifth
        # message is the second prompt only if the native session resumed.
        assert count in (1, 3, 5, 7)
        if count == 3 and self.quota(body["messages"]):
            return
        answer = count in (3, 7)
        if answer:
            start = dict(type="text", text="")
            delta = dict(type="text_delta", text=f"verified {count}")
        else:
            start = dict(type="tool_use", id=f"toolu_{count}", name="Write", input={})
            args = dict(file_path=f"/workspace/test{count}", content="sample")
            delta = dict(type="input_json_delta", partial_json=json.dumps(args))
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()

        def event(name, **fields):
            data = json.dumps(dict(type=name, **fields))
            self.wfile.write(f"event: {name}\ndata: {data}\n\n".encode())

        event("message_start", message=dict(id=f"msg_{count}", type="message", role="assistant",
              model=body["model"], content=[], usage=dict(input_tokens=5, output_tokens=1),
              stop_reason=None, stop_sequence=None))
        event("content_block_start", index=0, content_block=start)
        event("content_block_delta", index=0, delta=delta)
        event("content_block_stop", index=0)
        event("message_delta", delta=dict(stop_reason="end_turn" if answer else "tool_use", stop_sequence=None),
              usage=dict(output_tokens=4))
        event("message_stop")


http.server.ThreadingHTTPServer(("127.0.0.1", 48199), Provider).serve_forever()
