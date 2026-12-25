#!/usr/bin/python3
"""Exercise the actual socket and a loopback Chat Completions endpoint."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

bin_dir = Path(__file__).resolve().parents[1] / "target/debug"
calls = []


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        calls.append((self.path, self.headers.get("Authorization"), body))
        message = {"role": "assistant", "content": '{"kind":"answer","text":"fixture reply"}'}
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({"choices": [{"message": message, "finish_reason": "stop"}]}).encode())


with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Handler) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    config = Path(tmp) / "wisp"
    config.mkdir(mode=0o700)
    url = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
    (config / "provider.toml").write_text(f'endpoint="{url}"\nmodel="test-model"\n')
    env = dict(PATH="/usr/bin", HOME=tmp, XDG_RUNTIME_DIR=tmp, XDG_CONFIG_HOME=tmp)
    daemon = subprocess.Popen([bin_dir / "wispd"], env=env)

    def wisp(*args, ok=True):
        result = subprocess.run([bin_dir / "wisp", *args], env=env, capture_output=True,
                                timeout=8, text=True)
        assert (result.returncode == 0) == ok, result
        return result.stdout + result.stderr

    try:
        for _ in range(100):
            if (config / "control.sock").exists():
                break
            time.sleep(.02)
        assert "disabled" in wisp("assist", "--vision", "test", ok=False)
        for choice in ["deny", "allow"]:
            preview = wisp("assist", "--text", "test question")
            assert url in preview and "test-model" in preview
            assert not calls
            ticket = preview.split("wisp allow ")[1].split()[0]
            result = wisp(choice, ticket)
        assert "fixture reply" in result and len(calls) == 1
        path, auth, body = calls[0]
        assert path == "/v1/chat/completions" and auth is None
        assert body["model"] == "test-model" and body["messages"][-1]["content"] == "test question"
        assert body["response_format"]["type"] == "json_schema"
        assert "signed" not in wisp("model")
        print("PASS  provider selection, no auth leakage, consent and structured response")
    finally:
        daemon.terminate()
        daemon.wait(timeout=4)
        server.shutdown()
