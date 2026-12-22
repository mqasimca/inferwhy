# inferwhy

How many requests can a local LLM serve before users start waiting longer for the first word? This Rust CLI measures streaming responses, samples server queues and NVIDIA GPU metrics, and compares saved runs offline.

## Quick start

Build with stable Rust on Linux.

```sh
cargo install --locked --path .
```

Start a local server that supports streaming chat completions. For example, with llama.cpp and a compatible GGUF model, run the following in a separate terminal.

```sh
llama-server -m /path/to/model.gguf --host 127.0.0.1 --port 8080 --parallel 2 --metrics
```

Check model discovery and compare two concurrency limits.

```sh
inferwhy doctor
inferwhy benchmark -c 2 --requests 20 --save two.json
inferwhy benchmark -c 4 --requests 20 --save four.json
inferwhy compare two.json four.json
inferwhy report two.json --json
```

Use `--port` to change the local port and `benchmark --model ID` to skip discovery when the server lists several models. Use `inferwhy gpu` to inspect the default NVIDIA device or `--gpu 1` to select another. Benchmarking works without GPU telemetry or server metrics. Disable polling with `--no-gpu --no-metrics`.

## A two-slot server under load

A local CUDA llama.cpp server with two slots and a 4096-token context produced these results. Each cell is the median of three runs at that concurrency, including the median of the three within-run p95 values. All 180 measured requests succeeded.

| Concurrent requests | Output tokens/s | First output p95 | End-to-end p95 | Peak waiting |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 60.7 | 69 ms | 531 ms | 0 |
| 2 | 101.4 | 122 ms | 638 ms | 0 |
| 4 | 101.0 | 757 ms | 1271 ms | 2 |

Two concurrent requests increased throughput by 67% over one. At four, the server had two requests waiting and p95 time to first output grew sixfold for essentially the same throughput. For this workload, keep concurrency at two. To investigate further, change the slot count and repeat with the same model and context budget.

Run one sweep from the repository root with a fresh output directory.

```sh
INFERWHY=inferwhy scripts/sweep.sh run-1 8080
```

Each run uses two serial warmups, 20 measured requests and a 32-token output cap. The experiment rotated concurrency order across rounds (1/2/4, 2/4/1, 4/1/2). It used a repeated synthetic prompt with reasoning budget set to zero on the server. Cache reuse can improve results. Test longer inputs with `--prompt-repeats` and increase the sample size before setting production limits.

## Reading the measurements

- The client starts another request as soon as one finishes, up to the concurrency limit. Discovery and warmups are excluded. This workload has no independent arrival rate.
- First output starts at request dispatch and ends at the first nonempty content or reasoning delta. Role headers and empty chunks do not count. End-to-end time includes the final SSE `[DONE]` marker. Latency percentiles use nearest rank over successful requests.
- Aggregate throughput divides successful completion tokens by elapsed wall time, including time spent on failures. Missing `usage.completion_tokens` on any successful request leaves token throughput unavailable. Chunk counts are unreliable token counts.
- Decode time per token estimates the interval between first and last output divided by completion tokens minus one. Buffering and batching affect this estimate. Single-event streams lack a measurable interval.
- Optional polling samples server gauges at `/metrics` and whole-device NVML readings roughly every 200 ms. Short peaks may be missed. Other workloads can affect both sources. llama.cpp was tested live. vLLM gauge parsing was tested with fixtures.
- Comparison advice flags possible queueing when higher concurrency adds at least 25% to p95 first-output time, throughput grows less than 5%, and the server reports waiting requests. Keep model, server settings and hardware fixed when interpreting comparisons.

## Data handling and tests

The client connects only to HTTP on `127.0.0.1` with redirects and proxies disabled. Use a trusted local server since it controls its own logging and forwarding. Reports omit prompts, generated text, model IDs, paths and GPU identifiers. Saved files are created with owner-only permissions on Unix and existing files are never replaced. Use a separate record for model and hardware settings.

`--json` works with every command. Benchmark and report exit nonzero on request failures. The test suite runs against fixtures and a temporary loopback server without a GPU or model.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
scripts/package.sh
```

The packaging script builds a Linux x86-64 archive and SHA-256 checksum under `target/dist`. It requires Bash, Python 3 and GNU tar.
