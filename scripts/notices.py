"""Collect dependency notices from Cargo's locked native build inputs."""
import json
from pathlib import Path
import subprocess
import sys

host = next(line.split()[1] for line in subprocess.check_output(
    ["rustc", "-vV"], text=True).splitlines() if line.startswith("host:"))
metadata = subprocess.check_output([
    "cargo", "metadata", "--locked", "--offline", "--format-version", "1",
    "--filter-platform", host,
])
for package in json.loads(metadata)["packages"]:
    if package["source"] is None:
        continue
    root = Path(package["manifest_path"]).parent
    documents = sorted(path for path in root.iterdir() if path.is_file()
                       and path.name.upper().startswith(("LICENSE", "COPYING", "NOTICE")))
    if not documents:
        sys.exit(f"Missing dependency notices for {package['name']}")
    print(f"{package['name']} {package['version']}   {package['license']}")
    for doc in documents:
        print(f"--- {doc.name} ---")
        print(doc.read_text(encoding="utf-8"))
    print()
