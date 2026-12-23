"""Exercise the packaged CLI in a real Linux pseudo-terminal, without GPU access."""
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

STREAM = (Path(__file__).parent / "fixtures/completion.sse").read_bytes() + b"\n"


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(STREAM)

    def log_message(self, *args):
        pass


def exercise(port, key, save):
    # Keep the parent side open long enough to check the restored terminal mode.
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (26, 96))
    before = termios.tcgetattr(slave)
    cmd = [sys.argv[1], "dashboard", "--port", str(port),
           "--duration", "20" if key else "2", "--rps", "4",
           "--warmup", "0", "--no-gpu", "--no-metrics",
           "--model", "PRIVATE_MARKER", "--save", str(save)]
    process = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave,
                               start_new_session=True, env=dict(os.environ, TERM="xterm-256color"))
    output = bytearray()
    deadline = time.monotonic() + 10
    sent = False
    try:
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 65536))
            if key and not sent and b"inferwhy" in output:
                os.write(master, key)
                sent = True
            if process.poll() is not None:
                while select.select([master], [], [], 0)[0]:
                    output.extend(os.read(master, 65536))
                break
        else:
            raise AssertionError("dashboard failed to exit")
        assert process.returncode == (130 if key else 0), output[-250:]
        assert b"PRIVATE_MARKER" not in output
        assert b"\x1b[?1049h" in output and b"\x1b[?1049l" in output
        assert termios.tcgetattr(slave) == before
        if key:
            assert not save.exists()
        else:
            report = json.loads(save.read_text())
            assert report["succeeded"] == 8 and report["passed"]
            assert report["telemetry"]["gpu_samples"] == 0
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(slave)
        os.close(master)


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with tempfile.TemporaryDirectory() as tmp:
            for key in (b"q", b"\x03", None):
                exercise(server.server_port, key, Path(tmp) / "report.json")
        server.shutdown()
    print("Dashboard cancellation, completion and terminal restoration passed")
