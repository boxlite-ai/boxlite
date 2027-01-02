"""A Messages stream served only on the test Box's loopback interface."""
import http.server
import json


class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        assert self.path.split("?")[0] == "/v1/messages"
        assert self.headers["Authorization"] == "Bearer synthetic"
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        count = len(body["messages"])
        # Each turn includes a Write, its result, and an answer. The fifth
        # message is the second prompt only if the native session resumed.
        assert count in (1, 3, 5, 7)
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
