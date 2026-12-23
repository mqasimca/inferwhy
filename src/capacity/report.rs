//! Reconstruct the search from bounded, local reports. Render only typed fields.
use super::{Plan, Search, filename, search};
use crate::{load, show, write_new};
use serde::Serialize;
use std::{fs::File, io::Read, path::Path, process::ExitCode};

#[derive(Serialize, PartialEq, Eq)]
struct Workload {
    max_tokens: u32,
    prompt_repeats: u32,
    warmup: u32,
    timeout_seconds: u32,
}

#[derive(Serialize)]
struct Verified<'a> {
    schema: &'static str,
    reporter_version: &'static str,
    workload: Workload,
    rerun_argv: Vec<String>,
    #[serde(flatten)]
    result: Search<'a>,
}

impl Verified<'_> {
    fn markdown(&self) -> String {
        let s = &self.result;
        let mut lines = vec!["# Inference capacity report".to_string(), String::new()];
        if let Some(pair) = s.recommendation {
            let successes: u32 = s
                .trials
                .iter()
                .filter(|t| t.pair.rps == pair.rps && t.pair.concurrency == pair.concurrency)
                .map(|t| t.succeeded)
                .sum();
            lines.push(format!("**{} requests/s with a client cap of {}** met every target. All {successes} scheduled requests at this setting succeeded.",pair.rps,pair.concurrency));
            if s.at_rate_ceiling {
                lines.push(
                    "This was the highest configured rate. This search did not test higher rates."
                        .into(),
                );
            }
        } else {
            lines.push("**No tested pair passed** every required round.".into());
        }
        lines.push(format!("\nEach round scheduled arrivals for {} seconds. A setting qualified after {} consecutive passes with 100% success and all latency targets met.\n",s.duration_seconds,s.rounds));
        for (label, limit) in [
            ("First output p95", s.targets.max_first_ms),
            ("End-to-end p95", s.targets.max_end_ms),
            ("End-to-end p99", s.targets.max_p99_ms),
        ] {
            if let Some(ms) = limit {
                lines.push(format!("- {label} at most {ms} ms"));
            }
        }
        lines.push("\n## Measured rounds\n\n| Offered/s | Cap | Round | Succeeded | Done/s | First p95 | End p95 | End p99 | Verdict |\n| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |".into());
        for t in &s.trials {
            let ms = |v: Option<f64>, min| {
                v.filter(|_| t.succeeded >= min)
                    .map_or("n/a".into(), |n| format!("{n:.2}"))
            };
            let mut reasons = Vec::new();
            for (failure, count) in &t.failures {
                let reason = match failure {
                    inferwhy::Failure::AtCapacity => "skipped at client cap".to_owned(),
                    inferwhy::Failure::SchedulerMiss => "missed by scheduler".to_owned(),
                    other => format!("{other:?}"),
                };
                reasons.push(format!("{count} {reason}"));
            }
            for o in t
                .objectives
                .iter()
                .filter(|o| !o.passed && o.metric != "success_pct")
            {
                reasons.push(format!(
                    "{} {}",
                    match o.metric {
                        "first_p95_ms" => "first p95",
                        "end_p95_ms" => "end p95",
                        "end_p99_ms" => "end p99",
                        other => other,
                    },
                    o.reason.unwrap_or("above target")
                ));
            }
            let verdict = if t.passed {
                "Pass".into()
            } else {
                format!("Fail · {}", reasons.join(", "))
            };
            lines.push(format!(
                "| {} | {} | {} | {}/{} | {:.2} | {} | {} | {} | {} |",
                t.pair.rps,
                t.pair.concurrency,
                t.round,
                t.succeeded,
                t.scheduled,
                t.completed_per_second,
                ms(t.first_p95_ms, 20),
                ms(t.end_p95_ms, 20),
                ms(t.end_p99_ms, 100),
                verdict
            ));
        }
        lines.push("\nLatencies are in milliseconds. Verdicts use unrounded values. The table hides p95 below 20 successes and p99 below 100. Done/s includes drain time. A failed round eliminates the pair. The search stops at the first qualifying pair, testing higher rates first and smaller caps first within a rate.".into());
        lines.push(format!("\n## Repeat the workload\n\nThis command sends synthetic traffic to a local streaming server. Match the original model, hardware, server settings and cache conditions separately. Adjust the port and choose a fresh output directory.\n\n```sh\n{}\n```\n\nRecomputed from {} saved rounds with inferwhy {}. Results apply to the tested workload and settings.",self.rerun_argv.join(" "),s.trials.len(),self.reporter_version));
        lines.join("\n")
    }
}

fn rerun(plan: &Plan, w: &Workload) -> Vec<String> {
    let list = |values: &[u32]| {
        values
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut args = vec![
        "inferwhy".into(),
        "capacity".into(),
        "--rates".into(),
        list(&plan.rates),
        "--levels".into(),
        list(&plan.levels),
    ];
    for (flag, value) in [
        ("--duration", Some(plan.duration)),
        ("--rounds", Some(plan.rounds)),
        ("--max-first-ms", plan.latency.max_first_ms),
        ("--max-end-ms", plan.latency.max_end_ms),
        ("--max-p99-ms", plan.latency.max_p99_ms),
        ("--max-tokens", Some(w.max_tokens)),
        ("--prompt-repeats", Some(w.prompt_repeats)),
        ("--warmup", Some(w.warmup)),
        ("--timeout", Some(w.timeout_seconds)),
    ] {
        if let Some(n) = value {
            args.extend([flag.into(), n.to_string()]);
        }
    }
    args.extend(["--save-dir".into(), "capacity-repeat".into()]);
    args
}

fn regular(path: &Path) -> Result<(), &'static str> {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err("expected a regular capacity summary and all scheduled round files");
    }
    Ok(())
}

pub async fn run(
    dir: &Path,
    markdown: Option<&Path>,
    json: bool,
) -> Result<ExitCode, &'static str> {
    let path = dir.join("capacity.json");
    regular(&path)?;
    let mut bytes = Vec::new();
    const LIMIT: u64 = 8 * 1024 * 1024;
    File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| "cannot read capacity summary")?;
    if bytes.len() as u64 > LIMIT {
        return Err("capacity summary exceeds 8 MiB");
    }
    let mut plan: Plan = serde_json::from_slice(&bytes).map_err(|_| "invalid capacity plan")?;
    plan.prepare()?;
    let summary: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "invalid capacity summary")?;
    let mut workload = None;
    let result = search(&plan, async |pair, round| {
        let path = dir.join(filename(pair, round));
        regular(&path)?;
        let r = load(&path)?;
        let schedule = r.schedule.ok_or("expected a fixed-rate round")?;
        let current = Workload {
            max_tokens: r.workload.max_tokens,
            prompt_repeats: r.workload.prompt_repeats,
            warmup: r.workload.warmup,
            timeout_seconds: schedule.timeout_seconds,
        };
        if r.requests_per_second != f64::from(r.succeeded) * 1000. / r.wall_ms
            || schedule.requests_per_second != pair.rps
            || schedule.duration_seconds != plan.duration
            || r.workload.concurrency != pair.concurrency
            || workload.as_ref().is_some_and(|w| w != &current)
        {
            return Err("round settings disagree with the capacity search");
        }
        workload = Some(current);
        Ok(r)
    })
    .await?;
    if serde_json::to_value(&result).map_err(|_| "cannot verify search")? != summary {
        return Err("capacity summary disagrees with recomputed rounds");
    }
    let workload = workload.ok_or("empty capacity search")?;
    let report = Verified {
        schema: "inferwhy.capacity-report.v1",
        reporter_version: env!("CARGO_PKG_VERSION"),
        rerun_argv: rerun(&plan, &workload),
        workload,
        result,
    };
    if let Some(path) = markdown {
        write_new(path, report.markdown().as_bytes())?;
    }
    show(&report, json, || report.markdown())?;
    Ok(if report.result.recommendation.is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    })
}
