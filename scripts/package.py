"""Build the native release, inspect its contents and smoke-test the extracted archive."""
import gzip
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
TARGETS = {
    "x86_64-unknown-linux-gnu": "linux-x86_64",
    "aarch64-unknown-linux-gnu": "linux-aarch64",
    "aarch64-apple-darwin": "macos-aarch64",
    "x86_64-pc-windows-msvc": "windows-x86_64",
}


def make_archive(stage, archive):
    files = sorted(p for p in stage.rglob("*") if p.is_file())
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive, "w") as out:
            for file in files:
                name = file.relative_to(stage).as_posix()
                out.writestr(zipfile.ZipInfo(name), file.read_bytes(), zipfile.ZIP_DEFLATED)
    else:
        with archive.open("wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w") as out:
                for file in files:
                    info = out.gettarinfo(str(file), file.relative_to(stage).as_posix())
                    info.uid = info.gid = info.mtime = 0
                    info.uname = info.gname = ""
                    with file.open("rb") as stream:
                        out.addfile(info, stream)


def main():
    os.chdir(ROOT)
    host = next(line.split()[1] for line in subprocess.check_output(
        ["rustc", "-vV"], text=True).splitlines() if line.startswith("host:"))
    if host not in TARGETS:
        sys.exit(f"Unsupported release host {host}")
    windows = host.endswith("msvc")
    name = "inferwhy-" + TARGETS[host]
    exe = "inferwhy.exe" if windows else "inferwhy"
    home = Path.home()
    paths = [(home, "/build"), (ROOT, "/src"), (Path(os.getenv("CARGO_HOME", home / ".cargo")), "/cargo")]
    flags = [f"--remap-path-prefix={path}={dest}" for path, dest in paths]
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags))
    subprocess.run(["cargo", "build", "--release", "--locked"], env=env, check=True)
    binary = Path("target/release") / exe
    data = binary.read_bytes().lower().replace(b"\\", b"/")
    for path in ["/home/", "/users/", *(p.as_posix()+"/" for p, _ in paths)]:
        if path.lower().encode() in data:
            sys.exit("Local path in binary")
    dist = Path("target/dist")
    dist.mkdir(parents=True, exist_ok=True)
    archive = dist / (name + (".zip" if windows else ".tar.gz"))
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp) / "stage"
        stage.mkdir()
        shutil.copy(binary, stage / exe)
        if not windows:
            shutil.copy("scripts/sweep.sh", stage)
        for file in ["README.md", "docs/dashboard.png", "docs/guide.md", "docs/contracts.json",
                     "docs/study.md", *(f"docs/capacity/{run}.{ext}" for run in ("grid","extended") for ext in ("json","md"))]:
            (stage / file).parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(file, stage / file)
        notices = subprocess.check_output([sys.executable, "-X", "utf8", "scripts/notices.py"])
        (stage / "THIRD-PARTY-NOTICES.txt").write_bytes(notices)
        make_archive(stage, archive)
        unpacked = Path(tmp) / "verify"
        shutil.unpack_archive(archive, unpacked)
        program = str(unpacked / exe)
        subprocess.run([program, "--version"], check=True)
        result = json.loads(subprocess.check_output([program, "resilience", "--json"], timeout=30))
        if not result["passed"] or len(result["scenarios"]) != 4:
            sys.exit("Release failed recovery checks")
    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    (dist / "checksums.txt").write_bytes(f"{checksum}  {archive.name}\n".encode())
    print(archive.name, checksum)


if __name__ == "__main__":
    main()
