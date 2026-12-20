"""A stand-in model server for the window's tests: no model, only numbered lines at an even flow, so that where the view is can be told by them.

The message says how many lines and how many milliseconds between the pieces of one: `lines=300 ms=20`. The port is the one argument."""
import json
import re
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, body, code=200):
        text = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(text)))
        self.end_headers()
        self.wfile.write(text)

    def do_GET(self):
        if self.path.endswith("/models"):
            self.send({"object": "list", "data": [{"id": "even-flow", "object": "model"}]})
        elif self.path.endswith("/health"):
            self.send({"status": "ok"})
        else:
            self.send({"error": "none"}, 404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        asked = [m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]) for m in body.get("messages", []) if m["role"] == "user"]
        m = next((m for m in (re.search(r"lines=(\d+) ms=(\d+)", t) for t in reversed(asked)) if m), None)
        lines, ms = (int(m[1]), int(m[2])) if m else (1, 1)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True

        def out(text):
            self.wfile.write(f"data: {text}\n\n".encode())
            self.wfile.flush()

        pieces = ("which is long enough to be wrapped where the column is narrow and so to show ", "that its place in the view is the place it had.\n\n")
        try:
            for n in range(1, lines + 1):
                for piece in (f"Line {n} of the answer, ", *pieces):
                    out(json.dumps({"choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": None}]}))
                    time.sleep(ms / 1000)
            out(json.dumps({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 100, "completion_tokens": lines * 30, "total_tokens": 100 + lines * 30}}))
            out("[DONE]")
        except OSError:
            pass  # (the app went, or stopped it)


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
