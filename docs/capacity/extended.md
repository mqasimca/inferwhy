# Inference capacity report

**5 requests/s with a client cap of 4** met every target. All 300 scheduled requests at this setting succeeded.
This was the highest configured rate. This search did not test higher rates.

Each round scheduled arrivals for 30 seconds. A setting qualified after 2 consecutive passes with 100% success and all latency targets met.

- First output p95 at most 150 ms
- End-to-end p95 at most 500 ms

## Measured rounds

| Offered/s | Cap | Round | Succeeded | Done/s | First p95 | End p95 | End p99 | Verdict |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 5 | 2 | 1 | 149/150 | 4.95 | 103.57 | 364.17 | 390.04 | Fail · 1 skipped at client cap |
| 5 | 4 | 1 | 150/150 | 4.98 | 103.75 | 364.58 | 367.33 | Pass |
| 5 | 4 | 2 | 150/150 | 4.98 | 103.53 | 363.77 | 364.51 | Pass |

Latencies are in milliseconds. Verdicts use unrounded values. The table hides p95 below 20 successes and p99 below 100. Done/s includes drain time. A failed round eliminates the pair. The search stops at the first qualifying pair, testing higher rates first and smaller caps first within a rate.

## Repeat the workload

This command sends synthetic traffic to a local streaming server. Match the original model, hardware, server settings and cache conditions separately. Adjust the port and choose a fresh output directory.

```sh
inferwhy capacity --rates 5,4 --levels 2,4 --duration 30 --rounds 2 --max-first-ms 150 --max-end-ms 500 --max-tokens 16 --prompt-repeats 1 --warmup 1 --timeout 60 --save-dir capacity-repeat
```

Recomputed from 3 saved rounds with inferwhy 0.7.0. Results apply to the tested workload and settings.
