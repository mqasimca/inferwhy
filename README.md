# inferwhy

How many requests can a local LLM serve before users start waiting longer for the first word? This Rust CLI measures streaming responses, samples server queues and NVIDIA GPU metrics, and compares saved runs offline. [Simulate mixed traffic](#simulate-mixed-traffic), [find a sustainable rate](#capacity-planning), [watch a live test](#live-dashboard) or [check service objectives](#sustained-load-and-service-objectives).

[Installation and upgrades](docs/guide.md) · [Architecture](docs/guide.md#architecture) · [CLI and JSON contracts](docs/contracts.json) · [Performance and reliability study](docs/study.md)

## Quick start

Download a [release and its SHA-256 checksums](https://github.com/mqasimca/inferwhy/releases/latest) for Linux x86-64 or ARM64, Apple Silicon macOS or Windows x86-64. NVIDIA GPU sampling is available on Linux. You can also build from a checkout with stable Rust.

```sh
cargo install --locked --path .
```

To [test client resilience](#test-client-resilience) without a model, run `inferwhy resilience`.

For benchmarks, start a local server that supports streaming chat completions. For example, with llama.cpp and a compatible GGUF model, run the following in a separate terminal.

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

## Test client resilience

Run a failure drill without a model or GPU.

```sh
inferwhy resilience
inferwhy resilience --fault interrupted,rate-limit --failures 2 \
  --recovery-probes 3 --interval-ms 50 --max-recovery-ms 500 \
  --json --save drill.json
```

The command starts a temporary HTTP server on an automatically assigned `127.0.0.1` port. It uses the same HTTP client and streaming parser as the benchmarks. No requests go to your inference server. These timings describe the client and the synthetic test conditions. They cannot predict how long a production service takes to recover.

Each scenario starts with a healthy stream, injects two consecutive failures by default, then sends three fresh probes. The client must receive a complete stream for the baseline and every recovery probe. The fixture must receive each injected request and the client must classify the fault correctly.

| `--fault` | Injected behavior | Expected JSON failure |
| --- | --- | --- |
| `timeout` | Withhold the response beyond the request timeout | `timeout` |
| `rate-limit` | HTTP 429 | `rate_limit` |
| `interrupted` | Send a content event and end the stream without `[DONE]` | `incomplete` |
| `server-error` | HTTP 503 | `server` |

The clock starts when the final injected request finishes. It includes the wait before each probe. With the defaults, the three waits alone take 150 ms. `first_success_ms` measures time to the first healthy completion. `confirmed_ms` measures time to the last required completion and stays null if any recovery probe failed. `--max-recovery-ms` checks the unrounded confirmation time.

To see why both metrics matter, delay the first recovery response beyond the per-request timeout.

```sh
inferwhy resilience --fault server-error --timeout-ms 200 \
  --restore-delay-ms 500 --interval-ms 0 --json
```

The first recovery probe times out. Later probes can succeed, but the missed probe still fails the drill. Expect exit 4 and `recovery_failed`.

For automation, read `schema` (`inferwhy.resilience.v1`), `passed` and `scenarios[].reason`. Possible failure reasons are `baseline_failed`, `fault_mismatch`, `recovery_failed` and `recovery_too_slow`. Exit 0 means every scenario passed, 4 indicates a failed drill, 1 indicates a setup or output error, and 2 indicates invalid CLI arguments. `--save` writes a new JSON file even when a completed drill fails.

## Simulate mixed traffic

Preview a workload offline, then send synthetic requests to a local streaming chat server. Use a fresh directory for each run.

```sh
inferwhy simulate --profile mixed --rps 5 --duration 120 --seed 42 --plan-only --json
inferwhy simulate --profile mixed --rps 5 --duration 120 --seed 42 --save-dir experiment
```

The seed controls arrival offsets and request shapes. Separate random streams keep Poisson timing unchanged when switching profiles. Reuse the same binary, seed and settings to reproduce a schedule. Server responses, dispatch delays and cache behavior can vary.

| Profile | Prompt prefix repeats | Output token cap | Probability in mixed |
| --- | ---: | ---: | ---: |
| `short` | 1 | 16 | 50% |
| `long-prompt` | 32 | 16 | 25% |
| `long-output` | 1 | 64 | 25% |

Each synthetic counting prompt starts with its arrival index to reduce repeated-prefix reuse. The server may stop before the token cap. One serial warmup using the first shape is excluded by default.

- `--arrival poisson` (default) draws exponential gaps with mean 1 / RPS seconds. The request count varies. An empty draw exits before discovery.
- `--arrival fixed` spaces requests evenly at the specified rate.
- `--arrival burst` starts at the base rate, triples it, then returns to baseline. Each of the first two phases lasts the whole number of seconds in one third of the duration. Recovery gets the remainder. Choose at least three seconds and allow for the peak load.

The default client cap is four. Arrivals at the cap are skipped. Dispatch more than 10 ms late or beyond the scheduled window counts as a scheduler miss. Outstanding requests drain after the window. The simulator limits both expected and actual arrivals to 100,000. Exit 0 means every arrival succeeded or the preview completed. Exit 1 covers missed arrivals, request failures and operational errors. Use the saved report to distinguish them. Invalid CLI arguments exit 2.

### Reading simulation results

`--save-dir` writes `schedule.json` before discovery and `simulation.json` after measurement, including failed runs that completed. With `--json`, the preview emits `inferwhy.schedule.v1` with microsecond offsets. A live run emits `inferwhy.simulation.v1` with `overall`, `by_class`, `by_phase` and run-wide telemetry. These schemas are separate from fixed-rate `slo` inputs.

Each arrival belongs to one class and one phase based on its scheduled time. Percentiles use successful streams only. Check success counts first. The terminal hides p95 below 20 successes. JSON retains raw estimates, including p99, which needs at least 100 successes for useful interpretation.

On a two-slot llama.cpp server, I tested an 18-second burst at 3 base requests/s with a client cap of four.

```sh
inferwhy simulate --profile mixed --arrival burst --rps 3 --duration 18 --seed 42 -c 4
```

| Phase | Offered/s | Completed | Skipped at cap | First output p50 |
| --- | ---: | ---: | ---: | ---: |
| Baseline | 3 | 18/18 | 0 | 217 ms |
| Burst | 9 | 18/54 | 36 | 737 ms |
| Recovery | 3 | 15/18 | 3 | 550 ms |

The final burst request finished **722 ms** after the rate dropped. `burst_drain_ms` measures this overlap, with zero for requests that finished before the drop and null when no burst request was dispatched. Recovery still missed three arrivals. Drain time alone cannot establish when latency returned to baseline. These short synthetic runs describe this configuration only.

## Capacity planning

Use `inferwhy capacity` to answer two questions. What is the highest offered rate that meets your latency targets? What is the smallest client concurrency cap that sustains that rate?

```sh
inferwhy capacity --port 8080 --rates 4,5,6 --levels 1,2,4 \
  --duration 6 --rounds 2 --max-tokens 16 \
  --max-first-ms 150 --max-end-ms 500 --save-dir capacity-run
```

This command **sends synthetic traffic starting at the highest rate**. Choose a safe upper bound. At each rate it tries caps from smallest to largest. Each round uses the fixed arrival schedule and warmups from `load`. A skipped arrival, failed request or missed latency target rules out that pair immediately. The search stops when a pair passes every round. It leaves the server configuration unchanged.

- Supply at least one limit in milliseconds for first-output p95 (`--max-first-ms`), end-to-end p95 (`--max-end-ms`) or end-to-end p99 (`--max-p99-ms`). Each round needs at least 20 successes for p95 or 100 for p99. Increase `--duration` for low rates.
- Defaults are 1, 2, 4 and 8 requests per second, caps 1, 2 and 4, and two 20-second rounds. Up to 16 distinct rates and 16 distinct caps are supported. The full grid must fit within 100,000 scheduled requests, excluding warmups.
- With `--json`, read `recommendation.rps` and `recommendation.concurrency`. A null recommendation exits with code 4. Each entry in `trials` includes failure counts and objective verdicts. If `at_rate_ceiling` is true, higher rates remain untested.
- Use a new directory with `--save-dir`. It contains the summary in `capacity.json` and one ordinary load report per completed round. For example, replay the first trial with `inferwhy slo capacity-run/rps-6-c1-round-1.json --max-first-ms 150 --max-end-ms 500`.

On a two-slot llama.cpp server, the example selected **5 requests/s with a cap of 2**. Both rounds completed 30/30 requests. Worst first-output p95 was 104.5 ms and worst end-to-end p95 was 363.7 ms. At 6 requests/s, cap 4 completed all 36 requests but first-output p95 rose to 398.3 ms. Lower caps skipped arrivals at that rate.

The recommendation covers the specified rates, caps and workload. Completed requests per second includes drain time and can be lower than the offered rate. Confirm a short search with longer rounds and representative prompt and output lengths.

## Reproduce a capacity report

Why run longer? On the same two-slot llama.cpp server, 5 requests/s with a client cap of 2 passed both six-second rounds. In a 30-second round it skipped one of 150 arrivals. Cap 4 then completed all 300 requests across two 30-second rounds within both latency targets. The longer search tested rates up to 5 requests/s. It did not establish an absolute maximum.

| Study | Human report | Agent input |
| --- | --- | --- |
| Six-second rounds | [Read the search](docs/capacity/grid.md) | [JSON](docs/capacity/grid.json) |
| Thirty-second rounds | [Read the follow-up](docs/capacity/extended.md) | [JSON](docs/capacity/extended.json) |

Generate both formats from a completed `capacity --save-dir` directory made with v0.6 or v0.7. The command runs offline.

```sh
inferwhy capacity-report capacity-run --markdown study.md --json
```

With no flags, the command prints Markdown. It reads `capacity.json` (up to 8 MiB) and the required round reports (up to 64 KiB each), checks workload consistency, applies the same objectives and search order as the live command, and compares the reconstructed summary with the saved one. This checks internal consistency. It cannot authenticate the source or reconstruct raw request timings. Keep the original directory for verification. The published examples contain aggregate results only.

### Agent contract

- Check `schema` for `inferwhy.capacity-report.v1`. Exit 0 indicates a passing pair. Exit 4 still produces a report with a null `recommendation`. Exit 1 indicates an input or output error and exit 2 indicates invalid arguments.
- Read `recommendation.rps`, `recommendation.concurrency`, `at_rate_ceiling` and `trials[].objectives`. Use the objective verdicts for decisions. JSON keeps observed estimates even when there are too few successes to evaluate them.
- `reporter_version` identifies the renderer. `rerun_argv` reproduces the synthetic workload and search settings. Running it generates traffic. Choose a fresh output directory and confirm the local server, model, hardware, cache and telemetry settings separately. Model identifiers, ports, device identifiers and original paths are omitted.

## Live dashboard

![inferwhy displaying rolling latency, two running requests, a waiting request and current GPU measurements](docs/dashboard.png)

Start a local streaming chat server, then run this command in an interactive terminal. **The dashboard sends synthetic requests** at a fixed rate. It uses the same workload, concurrency cap, timeout, warmups, service objectives and final report as `load`.

```sh
inferwhy dashboard --port 8080 --duration 30 --rps 4 -c 4 --max-tokens 16 \
  --max-first-ms 150 --save live.json --markdown live.md
```

| Key | Action |
| --- | --- |
| `p` or Tab | Cycle p95, p99 and p50 on both latency charts |
| Space | Freeze or resume the view while the workload continues |
| `q`, Esc or Ctrl+C | Cancel the client run, restore the terminal and exit 130 without writing reports |

The display refreshes about four times per second. Charts share a 20-second time range. The colored lines show rolling percentiles for the latest 100 successful streams, or fewer while the window fills. Dots show the latest completion in each refresh interval. Early p99 estimates are noisy. The final service verdict uses the full run.

The queue chart preserves the highest sampled waiting count in each time column. Server labels and whole-device GPU readings show current samples. Missing or stale readings display as `n/a`. Output tokens/s is the running average since measurement began. Skipped arrivals include client cap and scheduling misses. Errors count failed dispatched requests.

Live hints flag queues, recent errors, client overload, KV occupancy of at least 90% and device memory use of at least 95%. Other clients and GPU workloads can affect these readings. Use `inferwhy explain live.json` after completion to inspect the evidence. In the screenshot, a local two-slot llama.cpp server had a waiting request and the client had recently reached its cap.

The full view needs 76 columns and 22 rows. Smaller terminals get a compact summary. For pipes or CI, use `inferwhy load --json`. Use new paths for each report.

## Sustained load and service objectives

Use `load` to offer a fixed number of requests each second, even when the server slows down. This example schedules 120 arrivals over 30 seconds and allows four requests in flight at once. The thresholds are examples for a short synthetic prompt.

```sh
inferwhy load --duration 30 --rps 4 -c 4 --max-tokens 16 --warmup 2 \
  --max-first-ms 150 --max-end-ms 500 --max-p99-ms 600 \
  --save baseline.json --markdown baseline.md
```

Repeat after a change to enforce the same absolute objectives and automatically check for regressions. Use new output paths for each run.

```sh
inferwhy load --duration 30 --rps 4 -c 4 --max-tokens 16 --warmup 2 \
  --max-first-ms 150 --max-end-ms 500 --max-p99-ms 600 \
  --baseline baseline.json --save candidate.json --markdown candidate.md --json
```

The JSON and Markdown reports include the measured values and verdicts even when a target fails. The JSON also includes structured regression details and can be used as a future baseline. Apply different objectives offline with `slo`. Each invocation evaluates only the requested thresholds plus the success requirement.

```sh
inferwhy slo candidate.json --min-success-pct 99.5 --max-first-ms 150 \
  --min-tokens-per-second 50 --baseline baseline.json --markdown review.md
```

### How the workload is measured

- The first arrival is due at the start of the timed interval. Subsequent arrivals use evenly spaced deadlines. The client skips a request when the in-flight cap is full (`at_capacity`) or its entire arrival interval has already expired (`scheduler_miss`). Neither reaches the server. Both count against success.
- Scheduling stops after `--duration` seconds. Outstanding requests drain up to their individual timeouts. Throughput includes the full scheduled interval and drain. Latency starts at actual dispatch and includes only successful requests. Always check success alongside latency.
- The limits are 1–3,600 seconds, 1–200 requests/s, up to 100,000 total arrivals and at most 128 concurrent requests. Warmups are serial and excluded. A failed warmup stops the experiment.
- New runs include nearest-rank p50, p90, p95 and p99. Histogram counts are per bucket, with inclusive upper bounds of 5, 10, 25, 50, 100, 250, 500, 1000, 2500 and 5000 ms, then an overflow bucket. The final bucket counts values above 5000 ms.
- Fixed-rate reports use schema 2. Fixed-count runs keep schema 1. Older reports remain readable. A missing p99 stays unavailable. Regression checks require identical schedules including timeouts and still enforce the [matched workload requirements](#check-a-performance-regression).

### Pass and fail rules

| Option | Target |
| --- | --- |
| `--min-success-pct` | Successful requests divided by all planned arrivals, default 100% |
| `--max-first-ms` | First-output p95, at least 20 successes |
| `--max-end-ms` | End-to-end p95, at least 20 successes |
| `--max-p99-ms` | End-to-end p99, at least 100 successes |
| `--min-tokens-per-second` | Aggregate output rate from reported completion tokens |

Limits are inclusive. Missing data or insufficient samples fail the requested objective. A p99 based on 100 observations can still be noisy. Use longer runs for deployment decisions.

`load` and `slo` exit with 0 on success, 1 on input or comparison errors, 2 on argument errors, 3 on regression and 4 on a failed objective. An objective failure takes precedence over a regression or an unavailable comparison. Review both sections of the report. With `--baseline`, use `--max-latency-increase` and `--max-throughput-drop` to override the default regression limits of 10% and 5%.

### CI reporting

For a GitHub Actions runner with inferwhy installed and two saved reports available, this step writes the findings to the job summary and preserves the original exit code. Use a fresh Markdown path.

```yaml
- name: Check inference performance
  shell: bash
  run: |
    status=0
    inferwhy slo candidate.json --baseline baseline.json --max-first-ms 150 \
      --markdown review.md || status=$?
    if test -f review.md; then cat review.md >> "$GITHUB_STEP_SUMMARY"; fi
    exit "$status"
```

### Local overload experiment

I ran the commands above on a local CUDA llama.cpp server with two slots, a 4,096-token context and reasoning budget zero. I then changed only the arrival rate to 12 requests/s. Each run used a repeated synthetic prompt for 30 seconds. The success target was 100%, first-output p95 at most 150 ms, end-to-end p95 at most 500 ms and end-to-end p99 at most 600 ms.

| Run | Completed / planned | First p95 | End p95 | End p99 | Tokens/s | Verdict |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| 4 requests/s | 120 / 120 | 103.3 ms | 348.4 ms | 361.1 ms | 63.9 | Pass |
| 4 requests/s repeat | 120 / 120 | 102.2 ms | 348.2 ms | 350.5 ms | 63.9 | Pass |
| 12 requests/s | 173 / 360 | 435.6 ms | 699.4 ms | 703.7 ms | 90.7 | Fail |

The repeat passed the regression check. The overload run delivered more tokens per second, but the client skipped 187 arrivals at the four-request cap. All 173 dispatched requests completed. Counting only those requests would have hidden the shortfall. The overload run used a different schedule, so its verdict uses absolute objectives only. These measurements describe this particular workload and device.

## Explain a saved run

```sh
inferwhy explain four.json
inferwhy explain four.json --baseline two.json --json
```

This command works offline with fixed-count and fixed-rate reports, including older reports without phase counters. Findings include an observation, confidence, a limitation and an experiment. High confidence refers to a recorded measurement. Medium confidence indicates a hypothesis to test. These labels are qualitative.

A single report can show a sampled queue, KV occupancy of at least 90%, device memory use of at least 95%, GPU activity or server preemptions. Peaks can occur at different times. A numeric concurrency recommendation requires a lower-concurrency baseline with otherwise identical workload settings, matching positive completion totals, positive throughput, at least 20 successes per run and no failures. The lower level is suggested for retesting when the higher level shows a queue, first-output p95 rises at least 25% and token throughput increases less than 5%.

The JSON includes the candidate report, paired changes when available, and stable finding codes. The optional `throughput_scaling_percent` divides the throughput ratio by the concurrency ratio and multiplies by 100. It describes scaling relative to a linear increase. GPU efficiency needs additional profiling. Reports containing request failures still produce diagnostics and exit with status 1.

### Reading server timings

For new runs, the client reads [vLLM production metrics](https://docs.vllm.ai/en/stable/usage/metrics/) after warmups and again after timing stops. It subtracts matching counter series and divides the combined histogram sum change by the count change. This weights each observation equally across engines. The optional `telemetry.window` contains server means for queue, prefill and decode, the preemption count, prefix hit percentage by queried token, and mean prompt plus generation tokens per engine step.

Unavailable counters, changed series, observed counter decreases and empty denominators leave the affected value unavailable. The client discards series labels. Two snapshots cannot detect a restart that catches up between samples. Other traffic and delayed server updates can affect the interval. A server mean cannot be subtracted from a client p95 to infer time in another phase.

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

### Where did the extra latency come from?

A separate v0.3 experiment used the same vLLM configuration and 40 measured requests per level per round. All 240 succeeded.

```sh
inferwhy tune --port 8000 --levels 4,8 --rounds 3 --warmup 2 \
  --requests 40 --max-tokens 32 --save-dir phases
inferwhy explain phases/round-1-c8.json --baseline phases/round-1-c4.json
```

| Concurrency | Output tokens/s | First-output p95 | Mean queue | Mean prefill | Mean decode |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 4 | 696.3 | 20.7 ms | 0.006 ms | 10.9 ms | 165.2 ms |
| 8 | 710.4 | 201.8 ms | 156.6 ms | 11.1 ms | 168.1 ms |

Each cell is the median of three run-level measurements. The queue grew while prefill and decode stayed close to their previous values. All three paired explanations suggested retesting at four.

I also ran one pair of longer prompt tests with `-c 4 --requests 20 --prompt-repeats 96 --max-tokens 8`. With prefix caching enabled, 95.0% of queried tokens hit and mean prefill took 11.0 ms. With `--no-enable-prefix-caching`, mean prefill took 22.3 ms. No tokens were queried for cache reuse in that run, so its hit rate was unavailable. This repeated prompt favors cache reuse.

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

- `benchmark` and `tune` replace completed requests up to the concurrency limit. `load`, `dashboard` and `capacity` use a fixed arrival schedule. Discovery and warmups are excluded.
- First output starts at request dispatch and ends at the first nonempty content or reasoning delta. Role headers and empty chunks do not count. End-to-end time includes the final SSE `[DONE]` marker. Latency percentiles use nearest rank over successful requests.
- Aggregate throughput divides successful completion tokens by elapsed wall time, including time spent on failures. Missing `usage.completion_tokens` on any successful request leaves token throughput unavailable. Chunk counts are unreliable token counts.
- Decode time per token estimates the interval between first and last output divided by completion tokens minus one. Buffering and batching affect this estimate. Single-event streams lack a measurable interval.
- Optional polling samples server gauges at `/metrics` and whole-device NVML readings roughly every 200 ms. Short peaks may be missed. Other workloads can affect both sources. Both llama.cpp and vLLM were tested live.
- Comparison advice flags possible queueing when higher concurrency adds at least 25% to p95 first-output time, throughput grows less than 5%, and the server reports waiting requests. Keep model, server settings and hardware fixed when interpreting comparisons.

## Data handling and tests

The client connects only to HTTP on `127.0.0.1` with redirects and proxies disabled. Use a trusted local server since it controls its own logging and forwarding. Reports omit prompts, generated text, model IDs, paths and GPU identifiers. Saved files are created with owner-only permissions on Unix and existing files are never replaced. Use a separate record for model and hardware settings.

`--json` works with every command except the interactive dashboard. Benchmark and report exit nonzero on request failures. The test suite runs against fixtures and a temporary loopback server without a GPU or model.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 scripts/package.py
python3 tests/contracts.py
```

The packaging script requires Python 3.11 or later and builds a native archive and SHA-256 checksum under `target/dist`. Windows users can run the scripts with `python`.
