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

## Tune concurrency on vLLM

With vLLM and the model installed, start a local server in another terminal.

```sh
vllm serve Qwen/Qwen2.5-0.5B-Instruct --host 127.0.0.1 --port 8000 \
  --served-model-name bench --enforce-eager --max-model-len 2048 \
  --max-num-seqs 4 --gpu-memory-utilization 0.45
```

The server may download model files. The client sends its synthetic workload to loopback only. The tuner works with llama.cpp too.

```sh
inferwhy doctor --port 8000
inferwhy tune --port 8000 --levels 1,2,4,8 --rounds 3 \
  --warmup 2 --requests 20 --max-tokens 32 --max-first-ms 100 \
  --save-dir sweep
```

The tuner sorts the levels and rotates the starting point each round. Each level runs a separate benchmark with its own warmups. A level is ineligible if any measured request fails, usage is missing or any round exceeds the optional first-output p95 limit. A warmup or setup error stops the sweep. Among eligible levels, the tuner recommends the **lowest concurrency within 5% of the best median throughput**. It leaves the server configuration unchanged.

Use a new directory for each sweep. With `--json`, read `recommended_concurrency` and each level's `excluded` reason. No eligible level produces a null recommendation and exit code 1.

### Live results

A local CUDA run with vLLM 0.35.0 and the configuration above completed all 240 measured requests. Each row shows median throughput, the largest within-run first-output p95 and the maximum sampled queue across three rounds.

| Concurrent requests | Output tokens/s | Worst first-output p95 | Peak waiting |
| ---: | ---: | ---: | ---: |
| 1 | 194.1 | 14.2 ms | 0 |
| 2 | 358.8 | 18.9 ms | 0 |
| 4 | 710.5 | 22.4 ms | 0 |
| 8 | 717.3 | 204.9 ms | 4 |

The tuner selected four. Eight added less than 1% throughput and exceeded the 100 ms limit. These numbers depend on the device, model, short repeated prompt and server settings. They do not predict performance for a different workload.

## Check a performance regression

Compare two runs at the same concurrency. This example checks repeatability within the sweep. For a deployment check, replace the second path with a report collected after the change.

```sh
inferwhy check sweep/round-1-c4.json sweep/round-2-c4.json \
  --max-latency-increase 10 --max-throughput-drop 5 --json
```

The default limits allow up to 10% growth in either first-output or end-to-end p95 and up to 5% loss of output tokens/s. Values exactly at the limits pass. The JSON includes the measured changes and a list of regressions.

| Exit | Meaning for `check` |
| ---: | --- |
| 0 | Within limits |
| 1 | Missing, invalid or incomparable input |
| 2 | Invalid command arguments |
| 3 | Regression detected |

Both reports must have the same workload settings, at least 20 successes each, no failures, matching nonzero completion token totals and positive measured rates and latencies. Keep the model, hardware and cache conditions consistent yourself. Reports omit their identities. A threshold check on two reports cannot establish statistical significance. Repeat close calls before acting.

### Controlled slowdown

I repeated the concurrency-four workload after reducing vLLM's `--max-num-seqs` from four to one. Both runs completed 20 requests and returned 640 output tokens. Against the first concurrency-four run, throughput fell from 710.5 to 195.3 tokens/s, first-output p95 rose from 20.3 to 505.3 ms, and end-to-end p95 rose from 183.9 to 657.6 ms. The check flagged all three metrics and exited with code 3. Two unchanged concurrency-four runs passed the default limits.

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
- Optional polling samples server gauges at `/metrics` and whole-device NVML readings roughly every 200 ms. Short peaks may be missed. Other workloads can affect both sources. Both llama.cpp and vLLM were tested live.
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
