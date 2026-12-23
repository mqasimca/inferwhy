//! Bounded open-loop simulation. Group by scheduled arrival, never completion order.
mod plan;
use crate::{BenchOptions, Target, create_sweep_dir, engine, show, write_new};
use inferwhy::{Distribution, Failure, distribution, stream::Sample, telemetry::Telemetry};
use plan::{Event, Phase, Settings};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    target: Target,
    #[command(flatten)]
    settings: Settings,
    /// Select a local model instead of single-model discovery
    #[arg(long)]
    model: Option<String>,
    /// Excluded serial warmups using the first scheduled shape
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u32).range(0..=20))]
    warmup: u32,
    /// Timeout in seconds per request
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u32).range(1..=3600))]
    timeout: u32,
    /// Skip NVIDIA polling
    #[arg(long)]
    no_gpu: bool,
    /// Skip server telemetry
    #[arg(long)]
    no_metrics: bool,
    /// Inspect the schedule without contacting the server or GPU
    #[arg(long)]
    plan_only: bool,
    /// Create a private directory for schedule.json and measured simulation.json
    #[arg(long)]
    save_dir: Option<PathBuf>,
}

#[derive(Serialize)]
struct Schedule<'a> {
    schema: &'static str,
    settings: &'a Settings,
    events: &'a [Event],
}

struct Outcome {
    event: Event,
    result: Result<Sample, Failure>,
    finished: Duration,
}

async fn dispatch(
    start: Instant,
    args: &Args,
    events: &[Event],
    client: &reqwest::Client,
    model: &str,
) -> Result<Vec<Outcome>, &'static str> {
    let mut tasks = JoinSet::new();
    let mut results = Vec::with_capacity(events.len());
    let end = Duration::from_secs(args.settings.duration.into());
    let stopped = |_| "simulation worker stopped";
    for (i, &event) in events.iter().enumerate() {
        let due = Duration::from_micros(event.offset_us);
        if start.elapsed() < due {
            tokio::time::sleep_until((start + due).into()).await;
        }
        while let Some(item) = tasks.try_join_next() {
            results.push(item.map_err(stopped)?);
        }
        // A close Poisson neighbor must not expire the previous arrival.
        let now = start.elapsed();
        let failure = if now >= end || now > due + Duration::from_millis(10) {
            Failure::SchedulerMiss
        } else if tasks.len() >= args.settings.concurrency as usize {
            Failure::AtCapacity
        } else {
            let c = client.clone();
            let port = args.target.port;
            // Distinct synthetic prefixes limit identical prompt reuse.
            let body = engine::payload(
                model,
                event.prompt_repeats,
                event.max_tokens,
                &format!("Trial {i}. "),
            );
            tasks.spawn(async move {
                let result = engine::request(&c, port, &body).await;
                Outcome {
                    event,
                    result,
                    finished: start.elapsed(),
                }
            });
            continue;
        };
        results.push(Outcome {
            event,
            result: Err(failure),
            finished: now,
        });
    }
    tokio::time::sleep_until((start + end).into()).await;
    while let Some(item) = tasks.join_next().await {
        results.push(item.map_err(stopped)?);
    }
    Ok(results)
}

#[derive(Serialize)]
struct Stats {
    scheduled: usize,
    succeeded: usize,
    failures: BTreeMap<Failure, u32>,
    first_output_ms: Option<Distribution>,
    end_to_end_ms: Option<Distribution>,
    output_tokens: Option<u64>,
}

impl Stats {
    fn collect<'a>(rows: impl Iterator<Item = &'a Outcome>) -> Self {
        let mut failures = BTreeMap::new();
        let mut first = Vec::new();
        let mut end = Vec::new();
        let mut tokens = Some(0u64);
        let mut scheduled = 0;
        for row in rows {
            scheduled += 1;
            match &row.result {
                Ok(s) => {
                    first.push(s.first_ms);
                    end.push(s.elapsed_ms);
                    tokens = tokens
                        .zip(s.completion_tokens)
                        .map(|(total, n)| total + u64::from(n));
                }
                Err(kind) => *failures.entry(*kind).or_default() += 1,
            }
        }
        let succeeded = first.len();
        Self {
            scheduled,
            succeeded,
            failures,
            first_output_ms: distribution(first),
            end_to_end_ms: distribution(end),
            output_tokens: tokens.filter(|_| succeeded > 0),
        }
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    schema: &'static str,
    version: &'static str,
    settings: &'a Settings,
    warmup: u32,
    timeout_seconds: u32,
    wall_ms: f64,
    completed_per_second: f64,
    burst_drain_ms: Option<f64>,
    histogram_upper_bounds_ms: &'static [u32],
    overall: Stats,
    by_class: BTreeMap<&'static str, Stats>,
    by_phase: BTreeMap<Phase, Stats>,
    telemetry: Telemetry,
}

impl Summary<'_> {
    fn text(&self) -> String {
        let mut lines = vec![
            format!(
                "{:?} arrivals, {} base req/s, {} seconds, seed {}, cap {}",
                self.settings.arrival,
                self.settings.rps,
                self.settings.duration,
                self.settings.seed,
                self.settings.concurrency
            ),
            "Group          Success    First p50   First p95     End p50     End p95 (ms)".into(),
        ];
        let mut row = |name: &str, s: &Stats| {
            let ms = |v: Option<f64>| v.map_or("n/a".into(), |n| format!("{n:.2}"));
            lines.push(format!(
                "{name:<12} {:>9} {:>12} {:>11} {:>11} {:>11}  {}",
                format!("{}/{}", s.succeeded, s.scheduled),
                ms(s.first_output_ms.as_ref().map(|d| d.p50)),
                ms(s.first_output_ms
                    .as_ref()
                    .filter(|_| s.succeeded >= 20)
                    .map(|d| d.p95)),
                ms(s.end_to_end_ms.as_ref().map(|d| d.p50)),
                ms(s.end_to_end_ms
                    .as_ref()
                    .filter(|_| s.succeeded >= 20)
                    .map(|d| d.p95)),
                s.failures
                    .iter()
                    .map(|(k, n)| format!("{n} {k:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        row("Overall", &self.overall);
        for (name, s) in &self.by_class {
            row(name, s);
        }
        if self.by_phase.len() > 1 {
            for (phase, s) in &self.by_phase {
                row(&format!("{phase:?}"), s);
            }
        }
        lines.push(format!(
            "{:.2} successful requests/s including drain. p95 needs 20 successes per group.",
            self.completed_per_second
        ));
        if let Some(ms) = self.burst_drain_ms {
            lines.push(format!(
                "Burst drain time was {ms:.1} ms after the rate dropped."
            ));
        }
        lines.join("\n")
    }
}

pub async fn run(args: Args, json: bool) -> Result<ExitCode, &'static str> {
    let settings = &args.settings;
    let events = plan::generate(settings)?;
    let plan = Schedule {
        schema: "inferwhy.schedule.v1",
        settings,
        events: &events,
    };
    if let Some(dir) = &args.save_dir {
        create_sweep_dir(dir)?;
        write_new(
            &dir.join("schedule.json"),
            &serde_json::to_vec_pretty(&plan).map_err(|_| "cannot serialize schedule")?,
        )?;
    }
    if args.plan_only {
        show(&plan, json, || {
            format!(
                "{} scheduled requests in {} seconds. Use --json to see all offsets and request shapes.",
                events.len(),
                settings.duration
            )
        })?;
        return Ok(ExitCode::SUCCESS);
    }
    let options = BenchOptions {
        model: args.model.clone(),
        max_tokens: events[0].max_tokens,
        prompt_repeats: events[0].prompt_repeats,
        warmup: args.warmup,
        timeout: args.timeout,
        no_gpu: args.no_gpu,
        no_metrics: args.no_metrics,
    };
    let (client, model) = engine::prepare(&args.target, &options).await?;
    let (rows, wall_ms, telemetry) =
        engine::monitored(&args.target, &options, None, async |start| {
            dispatch(start, &args, &events, &client, &model).await
        })
        .await?;
    let overall = Stats::collect(rows.iter());
    let mut classes = BTreeMap::new();
    let mut phases = BTreeMap::new();
    for row in &rows {
        classes
            .entry(row.event.class)
            .or_insert_with(Vec::new)
            .push(row);
        phases
            .entry(row.event.phase)
            .or_insert_with(Vec::new)
            .push(row);
    }
    let recovery = Duration::from_secs(u64::from(settings.duration / 3) * 2);
    let burst_drain_ms = rows
        .iter()
        .filter(|r| {
            r.event.phase == Phase::Burst
                && !matches!(r.result, Err(Failure::AtCapacity | Failure::SchedulerMiss))
        })
        .map(|r| r.finished)
        .max()
        .map(|d| d.saturating_sub(recovery).as_secs_f64() * 1000.);
    let summary = Summary {
        schema: "inferwhy.simulation.v1",
        version: env!("CARGO_PKG_VERSION"),
        settings,
        warmup: args.warmup,
        timeout_seconds: args.timeout,
        wall_ms,
        completed_per_second: overall.succeeded as f64 * 1000. / wall_ms,
        burst_drain_ms,
        histogram_upper_bounds_ms: &inferwhy::BOUNDS_MS,
        overall,
        by_class: classes
            .into_iter()
            .map(|(k, v)| (k, Stats::collect(v.into_iter())))
            .collect(),
        by_phase: phases
            .into_iter()
            .map(|(k, v)| (k, Stats::collect(v.into_iter())))
            .collect(),
        telemetry,
    };
    if let Some(dir) = &args.save_dir {
        write_new(
            &dir.join("simulation.json"),
            &serde_json::to_vec_pretty(&summary).map_err(|_| "cannot serialize simulation")?,
        )?;
    }
    show(&summary, json, || summary.text())?;
    Ok(crate::exit_status(summary.overall.failures.is_empty()))
}
