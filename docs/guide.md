# inferwhy 1.x operator guide

[Workload recipes](../README.md) · [CLI and JSON contracts](contracts.json) · [Performance study](study.md)

## Install and upgrade

Download one archive and `checksums.txt` from the [same GitHub release](https://github.com/mqasimca/inferwhy/releases/latest) into a fresh directory. The Linux builds use glibc on Ubuntu 24.04. Build from source if your system lacks the required runtime. The macOS and Windows builds are unsigned. Follow your organization's software installation policy.

| Platform | Archive |
| --- | --- |
| Linux x86-64 | `inferwhy-linux-x86_64.tar.gz` |
| Linux ARM64 | `inferwhy-linux-aarch64.tar.gz` |
| Apple Silicon macOS | `inferwhy-macos-aarch64.tar.gz` |
| Windows x86-64 | `inferwhy-windows-x86_64.zip` |

### Linux and macOS

Set the archive name from the table. Run these commands from the download directory. They verify the download, run the client drills without a GPU, then install for your user.

```sh
set -e
archive=inferwhy-linux-x86_64.tar.gz
expected=$(awk -v name="$archive" '$2 == name { print $1 }' checksums.txt)
actual=$(shasum -a 256 "$archive" | awk '{print $1}')
test -n "$expected" && test "$actual" = "$expected" || exit 1
mkdir unpacked
tar -xzf "$archive" -C unpacked
./unpacked/inferwhy --version
./unpacked/inferwhy resilience
mkdir -p "$HOME/.local/bin"
install -m 755 unpacked/inferwhy "$HOME/.local/bin/inferwhy"
export PATH="$HOME/.local/bin:$PATH"
```

If your Linux system only has `sha256sum`, substitute it for `shasum -a 256`. Add the PATH change to your shell profile for future sessions.

### Windows PowerShell

```powershell
$ErrorActionPreference = 'Stop'
$archive = 'inferwhy-windows-x86_64.zip'
$line = Get-Content checksums.txt | Where-Object { ($_ -split '\s+')[1] -eq $archive }
if (!$line -or (Get-FileHash $archive -Algorithm SHA256).Hash -ne ($line -split '\s+')[0]) { throw 'Checksum mismatch' }
Expand-Archive $archive -DestinationPath unpacked
.\unpacked\inferwhy.exe --version
.\unpacked\inferwhy.exe resilience
if ($LASTEXITCODE -ne 0) { throw 'Client drill failed' }
$bin = Join-Path $HOME 'bin'
New-Item -ItemType Directory -Force $bin | Out-Null
Copy-Item .\unpacked\inferwhy.exe $bin
$env:Path = "$bin;$env:Path"
```

Add that directory to your user PATH to use it in new terminals. On Windows, store reports in a directory with restricted access.

### Upgrade or roll back

Keep the prior archive, checksum file and original reports. Repeat the installation from a new directory, verify `inferwhy --version`, and run `inferwhy report` on a known benchmark before switching automation. To roll back, reinstall the prior verified binary. No daemon, database or migration step is required. To build from a checked-out tag, use stable Rust with `cargo install --locked --path . --force`.

## Architecture

```mermaid
flowchart TD
  CLI[CLI and argument validation] --> Plan[Benchmark, tune, load, capacity or simulation]
  Plan --> Client[HTTP client on loopback]
  Client --> Model[Local chat server]
  Model --> Stream[Bounded SSE decoder]
  Stream --> Stats[Latency, throughput and failures]
  Model --> Metrics[Optional server metrics]
  GPU[Linux NVML] --> Stats
  Metrics --> Stats
  Stats --> Report[Aggregate JSON reports]
  Stats --> Dashboard[Interactive dashboard for fixed rate]
  Report --> Offline[Offline analysis and gates]
  Drill[Resilience drill] --> Client
  Client --> Fixture[Temporary drill server]
  Fixture --> Stream
```

The benchmark client disables redirects and proxies. It uses HTTP on 127.0.0.1. Live benchmarking sends synthetic prompts and may incur costs if your server forwards them. Verify server logging and routing first. `resilience` creates its own loopback server. `simulate --plan-only` needs neither network nor GPU. NVIDIA telemetry is optional on Linux. Use server metrics on Windows and macOS.

```mermaid
flowchart LR
  A[Select highest remaining rate] --> B[Select smallest remaining cap]
  B --> C[Run a fixed-rate round]
  C --> D{All targets met?}
  D -->|Yes| E{Enough passing rounds?}
  E -->|No| C
  E -->|Yes| F[Recommend pair]
  D -->|No| G{Another cap?}
  G -->|Yes| B
  G -->|No| H{Another rate?}
  H -->|Yes| A
  H -->|No| I[Null recommendation, exit 4]
```

## Compatibility and automation

The 1.x interface covers existing command names, documented option meanings, exit codes and required JSON fields in [contracts.json](contracts.json). New optional fields, commands and flags may appear in minor releases. Ignore unknown fields, treat object order as insignificant and check the command and schema together. Human text, Markdown, rendered charts and internal Rust modules can change. Pin the binary and settings when reproducing schedules.

- `--json` writes one JSON object to stdout when a result exists. Keep stderr separate. Setup and argument errors may produce no object. Always check the exit code.
- In the catalog, `?` means nullable. A list of schemas means the command accepts either report generation. Commands without a schema field use the command and CLI major version. `dashboard` requires a terminal and writes the same saved report as `load`.
- Schema 1 benchmark and schema 2 fixed-rate measurements remain readable. `benchmark --json` and `report --json` now include histogram bounds and advice like the saved document. A histogram's final bucket holds observations above the last bound. Null means unavailable. Durations are milliseconds unless a field explicitly names another unit.
- Exit 0 means success, 1 an operational failure or unsuccessful workload, 2 invalid CLI syntax, 3 a regression, 4 a failed objective, drill or capacity search and 130 an interactive cancellation. A failed gate can still produce a complete report. Never turn a missing report into a pass.
- Save to fresh paths. Preserve the entire capacity directory to replay decisions. Keep server configuration separately. The CLI omits model IDs and raw prompts from reports. It cannot verify that two external servers used identical settings.

### Troubleshooting

| Symptom | Check |
| --- | --- |
| Discovery fails | Run `inferwhy doctor --port 8080`. Supply `--model ID` if the server exposes several models. |
| No token throughput | Check streaming usage support and the final completion token count. |
| Incomplete response | Check for the final SSE done marker. Run `inferwhy resilience --fault interrupted` to see the classification. |
| GPU unavailable | On Linux verify driver and NVML availability. Use `--no-gpu` for portable workloads. |
| Missing server gauges | Enable the local metrics endpoint or use `--no-metrics`. |
| Too few successes | Extend the duration. p95 gates require 20 successes, p99 gates require 100. |

## Release verification

CI runs formatting, Clippy with warnings denied, Rust tests, a native package build, a drill from the extracted archive and [contract tests](https://github.com/mqasimca/inferwhy/blob/main/tests/contracts.py). Linux also exercises terminal restoration in a pseudo-terminal. Release archives include dependency notices. Checksums verify file integrity against the downloaded manifest. They do not establish publisher identity.
