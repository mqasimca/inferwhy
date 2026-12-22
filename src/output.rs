use inferwhy::{Report, telemetry::Telemetry};
use serde::Serialize;

fn fmt(n: Option<f64>, unit: &str) -> String {
    n.map_or_else(|| "n/a".into(), |v| format!("{v:.2}{unit}"))
}

pub fn gpu(t: &Telemetry) -> String {
    if t.gpu_samples == 0 {
        return "GPU             no samples".into();
    }
    format!(
        "GPU peaks       {} busy    {} VRAM    {}    ({} samples)",
        fmt(t.peak_gpu_busy_percent.map(f64::from), "%"),
        fmt(t.peak_vram_percent, "%"),
        fmt(t.peak_power_w, " W"),
        t.gpu_samples
    )
}

fn server(t: &Telemetry) -> String {
    if t.server_samples == 0 {
        return "Server          no metrics sampled".into();
    }
    format!(
        "Server peaks    {} running    {} waiting    {} KV cache    ({} samples)",
        t.peak_running.map_or("n/a".into(), |v| v.to_string()),
        t.peak_waiting.map_or("n/a".into(), |v| v.to_string()),
        fmt(t.peak_kv_percent, "%"),
        t.server_samples
    )
}

pub fn doctor(models: usize, t: &Telemetry) -> String {
    let status = match models {
        0 => "Model discovery failed. Check the server and --port, or use benchmark --model.",
        1 => "One local model found. Ready to benchmark.",
        _ => "Multiple models found. Select one with benchmark --model.",
    };
    format!("{status}\n{}\n{}", server(t), gpu(t))
}

pub fn report(r: &Report) -> String {
    let w = &r.workload;
    let mut rows = vec![format!(
        "inferwhy   {}/{} successful   concurrency {}   {:.2} s",
        r.succeeded,
        w.requests,
        w.concurrency,
        r.wall_ms / 1000.
    )];
    if let Some(s) = r.schedule {
        rows.push(format!(
            "Offered load    {} requests/s for {} s",
            s.requests_per_second, s.duration_seconds
        ));
    }
    for (kind, n) in &r.failures {
        rows.push(format!("  {kind:?}   {n}"));
    }
    if r.succeeded > 0 {
        rows.push(format!(
            "\n{:<22}{:>10}{:>12}{:>12}{:>12}",
            "Latency (ms)", "p50", "p90", "p95", "p99"
        ));
        for (name, d) in [
            ("First output", &r.first_output_ms),
            ("End to end", &r.end_to_end_ms),
            ("Decode / token (est.)", &r.decode_ms_per_token),
        ] {
            rows.push(d.as_ref().map_or_else(
                || {
                    format!(
                        "{name:<22}{:>10}{:>12}{:>12}{:>12}",
                        "n/a", "n/a", "n/a", "n/a"
                    )
                },
                |p| {
                    format!(
                        "{name:<22}{:>10.2}{:>12}{:>12.2}{:>12}",
                        p.p50,
                        fmt(p.p90, ""),
                        p.p95,
                        fmt(p.p99, "")
                    )
                },
            ));
        }
        rows.push(format!(
            "\nThroughput      {}    {:.2} requests/s",
            fmt(r.tokens_per_second, " tokens/s"),
            r.requests_per_second
        ));
    }
    rows.push(server(&r.telemetry));
    rows.push(gpu(&r.telemetry));
    for hint in r.advice() {
        rows.push(format!("\n• {hint}"));
    }
    rows.join("\n")
}

#[derive(Serialize)]
pub struct Comparison {
    baseline_concurrency: u32,
    candidate_concurrency: u32,
    pub first_output_p95_change_percent: Option<f64>,
    end_to_end_p95_change_percent: Option<f64>,
    pub tokens_per_second_change_percent: Option<f64>,
    requests_per_second_change_percent: Option<f64>,
    warnings: Vec<&'static str>,
}

fn change(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    let a = a?;
    let n = (b? / a - 1.) * 100.;
    (a > 0. && n.is_finite()).then_some(n)
}

pub fn matched_load(a: &Report, b: &Report) -> bool {
    a.schedule == b.schedule
        && b.workload.concurrency > a.workload.concurrency
        && a.workload.max_tokens == b.workload.max_tokens
        && a.workload.prompt_repeats == b.workload.prompt_repeats
        && a.workload.warmup == b.workload.warmup
        && a.workload.requests == b.workload.requests
        && a.output_tokens == b.output_tokens
        && a.failures.is_empty()
        && b.failures.is_empty()
        && a.succeeded.min(b.succeeded) >= 20
        && a.output_tokens.is_some_and(|n| n > 0)
        && a.tokens_per_second.is_some_and(|n| n > 0.)
        && b.tokens_per_second.is_some_and(|n| n > 0.)
}

pub fn diminishing_returns(
    a: &Report,
    b: &Report,
    first_change: Option<f64>,
    rate_change: Option<f64>,
) -> bool {
    matched_load(a, b)
        && first_change.is_some_and(|v| v >= 25.)
        && rate_change.is_some_and(|v| v < 5.)
        && b.telemetry.peak_waiting.is_some_and(|v| v > 0)
}

pub fn compare(a: &Report, b: &Report) -> Result<Comparison, &'static str> {
    if a.succeeded == 0 || b.succeeded == 0 {
        return Err("both reports need successful requests");
    }
    let first_change = change(
        a.first_output_ms.as_ref().map(|d| d.p95),
        b.first_output_ms.as_ref().map(|d| d.p95),
    );
    let rate_change = change(a.tokens_per_second, b.tokens_per_second);
    let mut warnings = vec![];
    if diminishing_returns(a, b, first_change, rate_change) {
        warnings.push("Queueing observed at higher concurrency with worse p95 latency and little or no throughput gain. Recheck at the lower concurrency before raising the server's parallelism.");
    }
    if a.workload != b.workload || a.schedule != b.schedule {
        warnings.push(
            "Workload settings differ. Check which parameter changed before interpreting the result.",
        );
    }
    if !a.failures.is_empty() || !b.failures.is_empty() {
        warnings.push("Failures present. Latency only includes completed requests.");
    }
    if a.succeeded.min(b.succeeded) < 20 {
        warnings.push("Small sample sizes make tail comparisons noisy.");
    }
    warnings.push(
        "Verify model, device and cache conditions separately. Reports omit identifying metadata.",
    );
    Ok(Comparison {
        baseline_concurrency: a.workload.concurrency,
        candidate_concurrency: b.workload.concurrency,
        first_output_p95_change_percent: first_change,
        end_to_end_p95_change_percent: change(
            a.end_to_end_ms.as_ref().map(|d| d.p95),
            b.end_to_end_ms.as_ref().map(|d| d.p95),
        ),
        tokens_per_second_change_percent: rate_change,
        requests_per_second_change_percent: change(
            Some(a.requests_per_second),
            Some(b.requests_per_second),
        ),
        warnings,
    })
}

impl Comparison {
    pub fn text(&self) -> String {
        let mut rows = vec![format!(
            "Candidate vs baseline   concurrency {} → {}\n",
            self.baseline_concurrency, self.candidate_concurrency
        )];
        for (label, n) in [
            ("First output p95", self.first_output_p95_change_percent),
            ("End to end p95", self.end_to_end_p95_change_percent),
            ("Output tokens/s", self.tokens_per_second_change_percent),
            ("Requests/s", self.requests_per_second_change_percent),
        ] {
            rows.push(format!(
                "{label:<20}{}",
                n.map_or_else(|| "n/a".into(), |v| format!("{v:+.2}%"))
            ));
        }
        rows.extend(self.warnings.iter().map(|w| format!("\n• {w}")));
        rows.join("\n")
    }
}

#[derive(Serialize)]
pub struct Check {
    pub passed: bool,
    regressions: Vec<&'static str>,
    max_latency_increase_percent: u32,
    max_throughput_drop_percent: u32,
    comparison: Comparison,
}

impl Check {
    pub fn text(&self) -> String {
        let verdict = if self.passed {
            "PASS".into()
        } else {
            format!("FAIL — {}", self.regressions.join(", "))
        };
        format!(
            "{}\n\n{verdict} (latency increase limit {}%, throughput drop limit {}%)",
            self.comparison.text(),
            self.max_latency_increase_percent,
            self.max_throughput_drop_percent
        )
    }
}

pub fn check(a: &Report, b: &Report, latency: u32, drop: u32) -> Result<Check, &'static str> {
    if a.workload != b.workload || a.schedule != b.schedule {
        return Err("check requires identical workload settings, including concurrency");
    }
    if !a.failures.is_empty() || !b.failures.is_empty() || a.succeeded.min(b.succeeded) < 20 {
        return Err("check requires at least 20 successful requests per report and no failures");
    }
    if a.output_tokens != b.output_tokens || a.output_tokens.is_none_or(|n| n == 0) {
        return Err("check requires matching nonzero completion token counts");
    }
    for r in [a, b] {
        if r.tokens_per_second.is_none_or(|v| v <= 0.)
            || r.first_output_ms.as_ref().is_none_or(|d| d.p95 <= 0.)
            || r.end_to_end_ms.as_ref().is_none_or(|d| d.p95 <= 0.)
        {
            return Err("check requires positive latency and token throughput");
        }
    }
    let comparison = compare(a, b)?;
    let mut regressions = Vec::new();
    for (name, change, limit) in [
        (
            "first-output p95",
            comparison.first_output_p95_change_percent,
            latency,
        ),
        (
            "end-to-end p95",
            comparison.end_to_end_p95_change_percent,
            latency,
        ),
        (
            "tokens/s",
            comparison.tokens_per_second_change_percent.map(|x| -x),
            drop,
        ),
    ] {
        let value = change.ok_or("check requires measurable latency and token throughput")?;
        // A value exactly at the configured limit can round up after division.
        if value > f64::from(limit) + 1e-9 {
            regressions.push(name);
        }
    }
    Ok(Check {
        passed: regressions.is_empty(),
        regressions,
        max_latency_increase_percent: latency,
        max_throughput_drop_percent: drop,
        comparison,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use inferwhy::{Workload, stream::Sample};

    fn run(c: u32, first_ms: f64, waiting: u64, wall_ms: f64) -> Report {
        let samples = (0..20)
            .map(|_| {
                Ok(Sample {
                    first_ms,
                    elapsed_ms: first_ms + 100.,
                    completion_tokens: Some(16),
                    decode_ms_per_token: Some(6.),
                })
            })
            .collect();
        Report::new(
            Workload {
                requests: 20,
                concurrency: c,
                max_tokens: 16,
                warmup: 1,
                prompt_repeats: 1,
            },
            samples,
            wall_ms,
            Telemetry {
                peak_waiting: Some(waiting),
                ..Telemetry::default()
            },
        )
    }

    #[test]
    fn suggests_a_lower_load_only_with_queue_evidence() -> Result<(), &'static str> {
        let base = run(2, 100., 0, 5000.);
        let candidate = run(4, 500., 2, 5100.);
        let diff = compare(&base, &candidate)?;
        assert_eq!(diff.first_output_p95_change_percent, Some(400.));
        assert!(diff.text().contains("Queueing observed"));
        assert!(
            !compare(&base, &run(4, 500., 0, 5100.))?
                .text()
                .contains("Queueing observed")
        );
        assert!(
            !compare(&base, &run(4, 500., 2, 4000.))?
                .text()
                .contains("Queueing observed")
        );
        Ok(())
    }
    #[test]
    fn unavailable_percentages_stay_absent() {
        assert_eq!(change(Some(0.), Some(1.)), None);
        assert_eq!(change(None, Some(0.)), None);
    }
}
