# When does a higher concurrency cap help?

A two-slot llama.cpp server passed a short test at five requests per second with a client cap of two. A longer trial missed an arrival. Raising the cap to four allowed 300 of 300 scheduled requests to complete across two 30-second rounds. The server still had two execution slots.

## Fixed-rate experiment

I used a repeated synthetic counting prompt, a 16-token output cap, one excluded warmup per round and a 60-second request timeout. A setting needed two complete rounds, 100% success, first-output p95 at most 150 ms and end-to-end p95 at most 500 ms. A failed round eliminated that pair. The figures below are the worst per-round percentiles for each row.

| Offered/s | Client cap | Measured time | Successful arrivals | First p95 | End p95 |
| ---: | ---: | --- | ---: | ---: | ---: |
| 6 | 4 | 6 s | 36/36 | 398.32 ms | 653.24 ms |
| 5 | 2 | 2 × 6 s | 60/60 | 104.52 ms | 363.68 ms |
| 5 | 2 | 30 s | 149/150 | 103.57 ms | 364.17 ms |
| 5 | 4 | 2 × 30 s | 300/300 | 103.75 ms | 364.58 ms |

The failed 149/150 round had the lowest first-output p95 in this table. The client skipped an arrival at its cap, so that arrival never contributed a latency observation. Requiring success across all scheduled arrivals exposed the miss. At six requests per second, the opposite happened. All 36 requests completed at cap four, but both latency targets failed.

The [short report](capacity/grid.md) and [longer report](capacity/extended.md) include rerun commands. Change the output directory for the second command. These are measurements from v0.6, recomputed offline with v0.7. The [short JSON](capacity/grid.json) and [longer JSON](capacity/extended.json) retain individual verdicts. The longer search stopped at its highest configured rate, so five requests/s is a tested operating point only.

## Burst and recovery

A separate v0.8 test varied prompt length and output caps. The client offered three requests/s, nine during the middle six seconds, then three again. Each phase lasted six seconds. Keep the cap and seed fixed when repeating it.

```sh
inferwhy simulate --profile mixed --arrival burst --rps 3 --duration 18 --seed 42 -c 4 --save-dir burst-study
```

| Phase | Completed | Skipped at cap | Median first output |
| --- | ---: | ---: | ---: |
| Baseline | 18/18 | 0 | 217 ms |
| Burst | 18/54 | 36 | 737 ms |
| Recovery | 15/18 | 3 | 550 ms |

The final burst request finished 722 ms after the rate dropped. The recovery phase still missed three arrivals. A drained burst alone gives no guarantee that latency has recovered. Each phase had fewer than 20 successes, so the table uses medians. The synthetic mix, cache state and short observation windows limit generalization.

## Client reliability check

```sh
inferwhy resilience --max-recovery-ms 500 --json
inferwhy resilience --fault server-error --timeout-ms 200 --restore-delay-ms 500 --interval-ms 0 --json
```

The first drill injects two timeouts, two HTTP 429 responses, two interrupted streams and two HTTP 503 responses into the benchmark client. It requires a healthy baseline and three successful probes per scenario. The second command deliberately times out the first recovery probe. Expect exit 4 and a null confirmation time even if subsequent probes succeed. This isolates client classification and gate behavior from the model server.

Before making a production capacity decision, repeat longer trials with representative request sizes, cache behavior and background traffic. Record the exact model, runtime, hardware and settings privately alongside the reports.
