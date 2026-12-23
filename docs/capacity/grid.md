# Inference capacity report

**5 requests/s with a client cap of 2** met every target. All 60 scheduled requests at this setting succeeded.

Each round scheduled arrivals for 6 seconds. A setting qualified after 2 consecutive passes with 100% success and all latency targets met.

- First output p95 at most 150 ms
- End-to-end p95 at most 500 ms

## Measured rounds

| Offered/s | Cap | Round | Succeeded | Done/s | First p95 | End p95 | End p99 | Verdict |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 6 | 1 | 1 | 18/36 | 3.00 | n/a | n/a | n/a | Fail · 18 skipped at client cap, first p95 insufficient successes, end p95 insufficient successes |
| 6 | 2 | 1 | 27/36 | 4.39 | 101.92 | 393.42 | n/a | Fail · 9 skipped at client cap |
| 6 | 4 | 1 | 36/36 | 5.57 | 398.32 | 653.24 | n/a | Fail · first p95 above target, end p95 above target |
| 5 | 1 | 1 | 15/30 | 2.50 | n/a | n/a | n/a | Fail · 15 skipped at client cap, first p95 insufficient successes, end p95 insufficient successes |
| 5 | 2 | 1 | 30/30 | 4.90 | 104.52 | 363.68 | n/a | Pass |
| 5 | 2 | 2 | 30/30 | 4.91 | 104.01 | 363.28 | n/a | Pass |

Latencies are in milliseconds. Verdicts use unrounded values. The table hides p95 below 20 successes and p99 below 100. Done/s includes drain time. A failed round eliminates the pair. The search stops at the first qualifying pair, testing higher rates first and smaller caps first within a rate.

## Repeat the workload

This command sends synthetic traffic to a local streaming server. Match the original model, hardware, server settings and cache conditions separately. Adjust the port and choose a fresh output directory.

```sh
inferwhy capacity --rates 6,5,4 --levels 1,2,4 --duration 6 --rounds 2 --max-first-ms 150 --max-end-ms 500 --max-tokens 16 --prompt-repeats 1 --warmup 1 --timeout 60 --save-dir capacity-repeat
```

Recomputed from 6 saved rounds with inferwhy 0.7.0. Results apply to the tested workload and settings.
