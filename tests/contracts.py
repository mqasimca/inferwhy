"""Check the public 1.x contract against the release binary and a loopback fixture."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else ROOT / "target/release" / (
    "inferwhy.exe" if os.name == "nt" else "inferwhy")
SPEC = json.loads((ROOT / "docs/contracts.json").read_text())
TYPES = {"object": (dict,), "array": (list,), "num": (float, int),
         "int": (int,), "str": (str,), "bool": (bool,)}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, body):
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(b'{"data":[{"id":"PRIVATE_MARKER"}]}' if self.path == "/v1/models" else b"")

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.reply(b'data: {"choices":[{"delta":{"content":"PRIVATE_MARKER"}}],"usage":{"completion_tokens":1}}\n\ndata: [DONE]\n\n')


def run(*args, codes=(0,)):
    out = subprocess.run([BINARY, *args], capture_output=True, timeout=30)
    assert out.returncode in codes, (args[0], out.returncode, out.stderr)
    assert b"PRIVATE_MARKER" not in out.stdout + out.stderr
    return out.stdout.decode()


def check(command, *args, codes=(0,)):
    spec = SPEC["commands"][command]
    if "--plan-only" in args:
        spec = spec["plan_only"]
    data = json.loads(run(command, *args, "--json", codes=codes))
    if "schema" in spec:
        schema = spec["schema"]
        assert data["schema"] in (schema if isinstance(schema, list) else [schema])
    for key, kind in spec["fields"].items():
        value = data[key]
        if value is None and kind.endswith("?"):
            continue
        assert type(value) in TYPES[kind.rstrip("?")], (command, key, kind)
    return data


def verify(port, directory):
    assert run("--version").startswith(f"inferwhy {SPEC['major']}.")
    for cmd, spec in SPEC["commands"].items():
        help_text = run(cmd, "--help")
        options = re.findall(r"^\s+(?:-\w, )?(--[a-z-]+)", help_text, re.M)
        assert set(spec["options"]) <= set(options), cmd
    report = directory / "benchmark.json"
    paced = directory / "load.json"
    search = directory / "search"
    server = ["--port", str(port)]
    common = [*server, "--warmup", "0", "--no-gpu", "--no-metrics"]
    check("doctor", *server)
    check("benchmark", *common, "--requests", "20", "--save", report)
    check("report", report)
    check("compare", report, report)
    check("check", report, report)
    check("explain", report)
    check("tune", *common, "--levels", "1,2", "--requests", "2", "--rounds", "1")
    check("load", *common, "--rps", "4", "--duration", "1", "--save", paced)
    check("slo", paced)
    check("slo", report)
    check("simulate", "--plan-only")
    check("simulate", *common, "--arrival", "fixed", "--duration", "1", codes=(0, 1))
    check("capacity", *common, "--rates", "20", "--duration", "1", "--rounds", "1",
          "--levels", "4", "--max-end-ms", "5000", "--save-dir", search, codes=(0, 4))
    check("capacity-report", search, codes=(0, 4))
    check("resilience", "--fault", "interrupted", "--interval-ms", "0")
    assert not run("dashboard", "--json", codes=(1,))
    if run("gpu", "--json", codes=(0, 1)):
        check("gpu")


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server, tempfile.TemporaryDirectory() as tmp:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            verify(server.server_port, Path(tmp))
        finally:
            server.shutdown()
    print("Verified CLI options and JSON contracts")
