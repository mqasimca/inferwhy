//! Evaluate absolute targets and optional baseline comparisons, live or offline.
use crate::{output, show, write_new};
use clap::Args;
use inferwhy::{BOUNDS_MS, Report};
use serde::Serialize;
use std::{path::PathBuf, process::ExitCode};

fn percent(value: &str) -> Result<f64, &'static str> {
    value
        .parse::<f64>()
        .ok()
        .filter(|v| *v > 0. && *v <= 100.)
        .ok_or("expected a percentage in (0, 100]")
}

#[derive(Args, Serialize, serde::Deserialize)]
pub struct Latency {
    /// Upper limit on first-output p95 in milliseconds
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub max_first_ms: Option<u32>,
    /// Upper limit on end-to-end p95 in milliseconds
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub max_end_ms: Option<u32>,
    /// Upper limit on end-to-end p99 in milliseconds
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub max_p99_ms: Option<u32>,
}

#[derive(Args)]
pub struct Policy {
    /// Minimum successful percentage of all planned arrivals
    #[arg(long,default_value="100",value_parser=percent)]
    min_success_pct: f64,
    #[command(flatten)]
    latency: Latency,
    /// Minimum aggregate output tokens per second
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    min_tokens_per_second: Option<u32>,
    /// Also run the regression check against this report
    #[arg(long)]
    pub baseline: Option<PathBuf>,
    /// Allowed p95 latency increase (%) versus baseline
    #[arg(long,requires="baseline",value_parser=clap::value_parser!(u32).range(0..=10000))]
    max_latency_increase: Option<u32>,
    /// Allowed throughput loss (%) versus baseline
    #[arg(long,requires="baseline",value_parser=clap::value_parser!(u32).range(0..=100))]
    max_throughput_drop: Option<u32>,
    /// Write a new Markdown report, including failures
    #[arg(long)]
    pub markdown: Option<PathBuf>,
}

#[derive(Serialize)]
pub struct Objective {
    pub metric: &'static str,
    observed: Option<f64>,
    operator: &'static str,
    target: f64,
    pub passed: bool,
    pub reason: Option<&'static str>,
}

impl Objective {
    fn new(
        metric: &'static str,
        observed: Option<f64>,
        minimum: bool,
        target: f64,
        enough: bool,
    ) -> Self {
        let reason = if observed.is_none() {
            Some("unavailable")
        } else if !enough {
            Some("insufficient successes")
        } else {
            None
        };
        Self {
            metric,
            observed,
            operator: if minimum { ">=" } else { "<=" },
            target,
            reason,
            passed: reason.is_none()
                && observed.is_some_and(|v| if minimum { v >= target } else { v <= target }),
        }
    }
}

#[derive(Serialize)]
struct Evaluation<'a> {
    #[serde(flatten)]
    report: &'a Report,
    histogram_upper_bounds_ms: &'static [u32],
    passed: bool,
    objectives: Vec<Objective>,
    regression: Option<output::Check>,
    comparison_error: Option<&'static str>,
}

fn assess<'a>(r: &'a Report, p: &Policy, baseline: Option<&Report>) -> Evaluation<'a> {
    let objectives = objectives(r, &p.latency, p.min_success_pct, p.min_tokens_per_second);
    let (regression, comparison_error) = match baseline.map(|b| {
        output::check(
            b,
            r,
            p.max_latency_increase.unwrap_or(10),
            p.max_throughput_drop.unwrap_or(5),
        )
    }) {
        Some(Ok(c)) => (Some(c), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, None),
    };
    Evaluation {
        report: r,
        histogram_upper_bounds_ms: &BOUNDS_MS,
        passed: objectives.iter().all(|o| o.passed)
            && comparison_error.is_none()
            && regression.as_ref().is_none_or(|c| c.passed),
        objectives,
        regression,
        comparison_error,
    }
}

fn verdict(passed: bool) -> &'static str {
    if passed { "PASS" } else { "FAIL" }
}

impl Evaluation<'_> {
    fn status(&self) -> ExitCode {
        if self.passed {
            ExitCode::SUCCESS
        } else if self.objectives.iter().any(|o| !o.passed) {
            ExitCode::from(4)
        } else if self.comparison_error.is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::from(3)
        }
    }

    fn summary(&self) -> String {
        let mut rows = vec![
            format!(
                "## Service objectives · {}",
                verdict(self.objectives.iter().all(|o| o.passed))
            ),
            String::from("\n| Metric | Observed | Target | Result |"),
            String::from("| --- | ---: | ---: | --- |"),
        ];
        for o in &self.objectives {
            let observed = o
                .observed
                .map_or_else(|| "n/a".to_string(), |v| format!("{v:.3}"));
            let result = o.reason.unwrap_or_else(|| verdict(o.passed));
            rows.push(format!(
                "| {} | {observed} | {} {} | {result} |",
                o.metric, o.operator, o.target
            ));
        }
        if let Some(e) = self.comparison_error {
            rows.push(format!("\n## Regression check · unavailable\n\n{e}"));
        }
        if let Some(check) = &self.regression {
            rows.push(format!(
                "\n## Regression check · {}\n\n```text\n{}\n```",
                verdict(check.passed),
                check.text()
            ));
        }
        rows.join("\n")
    }

    fn markdown(&self) -> String {
        let r = self.report;
        let mut rows = vec![format!(
            "# inferwhy · {}\n\n```text\n{}\n```\n\n{}",
            verdict(self.passed),
            output::report(r),
            self.summary()
        )];
        if let Some((first, end)) = r
            .first_output_ms
            .as_ref()
            .and_then(|d| d.histogram)
            .zip(r.end_to_end_ms.as_ref().and_then(|d| d.histogram))
        {
            rows.push("\n## Latency distribution\n\nCounts of successful requests per bucket. Upper limits are inclusive.\n\n| Milliseconds | First output | End to end |\n| --- | ---: | ---: |".into());
            let mut lower = 0;
            for (i, (a, b)) in first.iter().zip(end).enumerate() {
                let label = if let Some(&upper) = BOUNDS_MS.get(i) {
                    let label = if i == 0 {
                        format!("≤ {upper}")
                    } else {
                        format!("({lower}, {upper}]")
                    };
                    lower = upper;
                    label
                } else {
                    format!("> {lower}")
                };
                rows.push(format!("| {label} | {a} | {b} |"));
            }
        }
        rows.join("\n")
    }
}

pub fn finish(
    report: &Report,
    policy: &Policy,
    baseline: Option<&Report>,
    json: bool,
    save: Option<&std::path::Path>,
) -> Result<ExitCode, &'static str> {
    let evaluation = assess(report, policy, baseline);
    if let Some(path) = save {
        let data =
            serde_json::to_vec_pretty(&evaluation).map_err(|_| "cannot serialize evaluation")?;
        write_new(path, &data)?;
    }
    if let Some(path) = &policy.markdown {
        write_new(path, evaluation.markdown().as_bytes())?;
    }
    show(&evaluation, json, || {
        format!("{}\n\n{}", output::report(report), evaluation.summary())
    })?;
    Ok(evaluation.status())
}

pub fn objectives(
    r: &Report,
    p: &Latency,
    min_success_pct: f64,
    min_tokens_per_second: Option<u32>,
) -> Vec<Objective> {
    let success = 100. * f64::from(r.succeeded) / f64::from(r.workload.requests);
    let mut objectives = vec![Objective::new(
        "success_pct",
        Some(success),
        true,
        min_success_pct,
        true,
    )];
    let end = r.end_to_end_ms.as_ref();
    for (metric, value, limit, count) in [
        (
            "first_p95_ms",
            r.first_output_ms.as_ref().map(|d| d.p95),
            p.max_first_ms,
            20,
        ),
        ("end_p95_ms", end.map(|d| d.p95), p.max_end_ms, 20),
        ("end_p99_ms", end.and_then(|d| d.p99), p.max_p99_ms, 100),
    ] {
        if let Some(limit) = limit {
            objectives.push(Objective::new(
                metric,
                value,
                false,
                f64::from(limit),
                r.succeeded >= count,
            ));
        }
    }
    if let Some(limit) = min_tokens_per_second {
        objectives.push(Objective::new(
            "tokens_per_second",
            r.tokens_per_second,
            true,
            f64::from(limit),
            true,
        ));
    }
    objectives
}
