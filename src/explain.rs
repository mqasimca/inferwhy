//! Offline, evidence-based diagnostics. Never infer server timings from client p95s.
use crate::output::{self, Comparison};
use inferwhy::Report;
use serde::Serialize;

#[derive(Serialize)]
struct Finding {
    code: &'static str,
    confidence: &'static str,
    evidence: String,
    limitation: &'static str,
    experiment: String,
}

#[derive(Serialize)]
pub struct Diagnosis<'a> {
    schema: u32,
    report: &'a Report,
    comparison: Option<Comparison>,
    throughput_scaling_percent: Option<f64>,
    recommended_concurrency: Option<u32>,
    findings: Vec<Finding>,
    limitations: Vec<&'static str>,
}

impl Diagnosis<'_> {
    fn add(
        &mut self,
        code: &'static str,
        confidence: &'static str,
        evidence: String,
        limitation: &'static str,
        experiment: impl Into<String>,
    ) {
        self.findings.push(Finding {
            code,
            confidence,
            evidence,
            limitation,
            experiment: experiment.into(),
        });
    }

    pub fn text(&self) -> String {
        let r = self.report;
        let metric = |v: Option<f64>| v.map_or_else(|| "n/a".to_owned(), |n| format!("{n:.2}"));
        let mut rows = vec![
            format!(
                "Inference diagnostics   concurrency {}   {}/{} successful",
                r.workload.concurrency, r.succeeded, r.workload.requests
            ),
            format!(
                "First output p95 (ms) {}   Output tokens/s {}",
                metric(r.first_output_ms.as_ref().map(|d| d.p95)),
                metric(r.tokens_per_second)
            ),
        ];
        if let Some(w) = &r.telemetry.window {
            rows.push(format!(
                "Server means (ms)   queue {}   prefill {}   decode {}",
                metric(w.mean_queue_ms),
                metric(w.mean_prefill_ms),
                metric(w.mean_decode_ms)
            ));
            rows.push(format!(
                "Preemptions   {}",
                w.preemptions
                    .map_or_else(|| "n/a".to_owned(), |n| n.to_string())
            ));
        }
        if let Some(diff) = &self.comparison {
            rows.push(format!(
                "Change vs baseline (%)   first p95 {}   tokens/s {}",
                metric(diff.first_output_p95_change_percent),
                metric(diff.tokens_per_second_change_percent)
            ));
        }
        for f in &self.findings {
            rows.push(format!(
                "\n[{} confidence] {}\n  {}\n  Limit: {}\n  Test: {}",
                f.confidence,
                f.code.replace('_', " "),
                f.evidence,
                f.limitation,
                f.experiment
            ));
        }
        if self.findings.is_empty() {
            rows.push("\nNo diagnostic rule triggered.".into());
        }
        for note in &self.limitations {
            rows.push(format!("• {note}"));
        }
        rows.join("\n")
    }
}

pub fn diagnose<'a>(
    r: &'a Report,
    baseline: Option<&Report>,
) -> Result<Diagnosis<'a>, &'static str> {
    let t = &r.telemetry;
    let mut d = Diagnosis {
        schema: 1,
        report: r,
        comparison: None,
        throughput_scaling_percent: None,
        recommended_concurrency: None,
        findings: vec![],
        limitations: vec![],
    };
    if let Some(a) = baseline {
        if !output::matched_load(a, r) {
            return Err(
                "use a lower concurrency with otherwise matching workloads, equal token counts, positive throughput, at least 20 successes each and no failures",
            );
        }
        let diff = output::compare(a, r)?;
        let first = diff.first_output_p95_change_percent;
        let rate = diff.tokens_per_second_change_percent;
        if output::diminishing_returns(a, r, first, rate)
            && let (Some(wait), Some(gain)) = (first, rate)
        {
            let c = a.workload.concurrency;
            d.recommended_concurrency = Some(c);
            let current = r.workload.concurrency;
            d.add(
                "diminishing_returns",
                "medium",
                format!("Concurrency {c} → {current}. First-output p95 {wait:+.1}%, output throughput {gain:+.2}% with a sampled queue."),
                "Two runs cannot establish the optimum. Verify the same model, device and cache conditions.",
                format!("Retest at concurrency {c} and repeat both levels in alternating order."));
        }
        if let Some(gain) = rate {
            let factor = f64::from(r.workload.concurrency) / f64::from(a.workload.concurrency);
            let efficiency = (100. + gain) / factor;
            d.throughput_scaling_percent = Some(efficiency);
            d.add(
                "throughput_scaling",
                "high",
                format!("With {factor:.2}× the concurrency, throughput reached {efficiency:.1}% of linear scaling."),
                "Concurrency is a client limit. This ratio cannot measure GPU or batch occupancy.",
                "Compare intermediate concurrency levels with a fixed output length.");
        }
        if let Some((old, new)) = a
            .telemetry
            .window
            .as_ref()
            .and_then(|w| w.mean_queue_ms)
            .zip(t.window.as_ref().and_then(|w| w.mean_queue_ms))
        {
            d.add(
                "queue_time",
                "high",
                format!("Mean server queue time changed from {old:.3} ms to {new:.3} ms."),
                "Averages and client tail latencies summarize different distributions.",
                "Repeat with a fixed server slot count and compare mean prefill and decode times.",
            );
        }
        d.comparison = Some(diff);
    }
    if !r.failures.is_empty() {
        d.add(
            "request_failures",
            "high",
            format!(
                "{} failed requests: {:?}.",
                r.workload.requests - r.succeeded,
                r.failures
            ),
            "Latency distributions only include successful streams.",
            "Resolve failures and rerun before tuning.",
        );
    }
    if let Some(n) = t.peak_waiting.filter(|&n| n > 0) {
        d.add(
            "server_queue",
            "high",
            format!("Peak waiting requests {n} across {} server samples.",t.server_samples),
            "Server gauges include other clients. Running and waiting peaks can occur at different times.",
            "Isolate the server and repeat at lower concurrency. Compare queue time and first-output p95.");
    }
    if let Some(v) = t.peak_kv_percent.filter(|&n| n >= 90.) {
        d.add(
            "kv_cache_pressure",
            "medium",
            format!("Peak KV cache occupancy {v:.2}%."),
            "Occupancy alone cannot confirm eviction or preemption.",
            "Shorten prompts at the same concurrency and compare preemptions.",
        );
    }
    if let Some(v) = t.peak_vram_percent.filter(|&n| n >= 95.) {
        d.add(
            "high_vram",
            "high",
            format!("Device memory reached {v:.2}%."),
            "Reservations and other processes count toward memory usage.",
            "Record idle usage and repeat with a smaller context budget.",
        );
    }
    if let Some(v) = t.peak_gpu_busy_percent {
        d.add(
            "gpu_activity",
            "high",
            format!("Peak GPU busy {v}% over {} device samples.", t.gpu_samples),
            "Device-wide peaks cannot distinguish memory bandwidth from compute limits.",
            "Compare sustained utilization and throughput across a longer concurrency sweep.",
        );
    } else {
        d.limitations
            .push("GPU utilization unavailable. Check NVML and the selected device.");
    }

    if let Some(w) = &t.window {
        d.limitations
            .push("Server counters cover the whole scrape interval and may include other clients.");
        if let Some(n) = w.preemptions.filter(|&n| n > 0) {
            d.add(
                "preemptions",
                "high",
                format!("Server preemptions increased by {n}."),
                "The counter cannot identify which requests were preempted or why.",
                "Lower concurrency and compare preemption count and KV occupancy.",
            );
        }
        if let (Some(p), Some(g)) = (w.mean_prefill_ms, w.mean_decode_ms) {
            let test = if p > g {
                "Vary prompt length at a fixed output cap and compare prefill time."
            } else {
                "Vary the output cap at fixed prompt length and compare decode time."
            };
            d.add(
                "phase_timing",
                "high",
                format!("Mean prefill {p:.2} ms and decode {g:.2} ms per request."),
                "Server means exclude client transport and cannot partition a client percentile.",
                test,
            );
        } else {
            d.limitations.push(
                "Incomplete server phase timings. First output includes queueing and transport.",
            );
        }
        if let Some(v) = w.prefix_hit_percent {
            d.add(
                "prefix_reuse",
                "high",
                format!("{v:.2}% of queried prefix tokens were cache hits."),
                "Identical synthetic prompts may overstate reuse in production.",
                "Repeat with prefix caching disabled and compare mean prefill time.",
            );
        }
        if w.prefix_hit_percent.is_none() {
            d.limitations
                .push("Prefix hit rate unavailable. Check cache configuration and query counts.");
        }
        if let Some(v) = w.mean_tokens_per_step {
            d.add(
                "batching",
                "high",
                format!("Mean tokens processed per engine step {v:.2}."),
                "This mixes prompt and generation tokens. It cannot measure GPU efficiency alone.",
                "Hold prompt and output lengths fixed. Compare tokens per step, output rate and queue time across levels.");
        }
    } else {
        d.limitations.push("No server counter deltas. Phase times, preemptions, prefix reuse and tokens per step are unavailable.");
    }
    if t.peak_waiting.is_none() {
        d.limitations
            .push("No queue samples. Missing telemetry cannot rule out waiting.");
    }
    if r.succeeded < 20 {
        d.limitations
            .push("Fewer than 20 successes. Tail latency is noisy.");
    }
    if r.tokens_per_second.is_none() {
        d.limitations
            .push("No reliable token throughput. Check completion usage.");
    }
    Ok(d)
}
