//! Search a finite grid in recommendation order. A single failed round rules out a pair.
pub mod report;
use crate::{BenchOptions, Target, create_sweep_dir, engine, save, show, slo, write_new};
use clap::Args;
use inferwhy::{Failure, Schedule};
use serde::Serialize;
use std::{collections::BTreeMap, io::IsTerminal, path::PathBuf, process::ExitCode};

#[derive(Args, serde::Deserialize)]
pub struct Plan {
    /// Offered requests per second, highest tested first (up to 16 distinct rates)
    #[arg(long, value_delimiter=',', default_value="1,2,4,8", value_parser=clap::value_parser!(u32).range(1..=200))]
    rates: Vec<u32>,
    /// Client concurrency caps, smallest tested first (up to 16 distinct levels)
    #[arg(long, value_delimiter=',', default_value="1,2,4", value_parser=clap::value_parser!(u32).range(1..=128))]
    levels: Vec<u32>,
    /// Scheduled seconds per round at each pair
    #[arg(long,default_value_t=20,value_parser=clap::value_parser!(u32).range(1..=3600))]
    #[serde(rename = "duration_seconds")]
    duration: u32,
    /// Consecutive passing rounds required per pair
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u32).range(1..=9))]
    rounds: u32,
    #[command(flatten)]
    #[serde(rename = "targets")]
    latency: slo::Latency,
    /// Create a private directory for load reports and capacity.json
    #[arg(long)]
    #[serde(skip)]
    save_dir: Option<PathBuf>,
}

impl Plan {
    fn prepare(&mut self) -> Result<(), &'static str> {
        let p = &self.latency;
        if !(1..=3600).contains(&self.duration)
            || !(1..=9).contains(&self.rounds)
            || self.rates.iter().any(|r| !(1..=200).contains(r))
            || self.levels.iter().any(|c| !(1..=128).contains(c))
            || [p.max_first_ms, p.max_end_ms, p.max_p99_ms].contains(&Some(0))
        {
            return Err("invalid capacity settings");
        }
        if p.max_first_ms.or(p.max_end_ms).or(p.max_p99_ms).is_none() {
            return Err("specify --max-first-ms, --max-end-ms or --max-p99-ms");
        }
        for list in [&mut self.rates, &mut self.levels] {
            list.sort_unstable();
            if !(1..=16).contains(&list.len()) || list.windows(2).any(|w| w[0] == w[1]) {
                return Err("choose 1 to 16 distinct rates and 1 to 16 distinct levels");
            }
        }
        let minimum = self.rates[0] * self.duration;
        if p.max_p99_ms.is_some() && minimum < 100 {
            return Err("p99 needs at least 100 scheduled requests per round at every rate");
        }
        if minimum < 20 {
            return Err("p95 needs at least 20 scheduled requests per round at every rate");
        }
        let total = self.rates.iter().sum::<u32>() * self.duration;
        if u64::from(total) * self.levels.len() as u64 * u64::from(self.rounds) > 100_000 {
            return Err("limit the full search to 100000 scheduled requests");
        }
        self.rates.reverse();
        Ok(())
    }
}

#[derive(Serialize, Copy, Clone)]
struct Pair {
    rps: u32,
    concurrency: u32,
}

#[derive(Serialize)]
struct Trial {
    #[serde(flatten)]
    pair: Pair,
    round: u32,
    scheduled: u32,
    succeeded: u32,
    failures: BTreeMap<Failure, u32>,
    completed_per_second: f64,
    first_p95_ms: Option<f64>,
    end_p95_ms: Option<f64>,
    end_p99_ms: Option<f64>,
    passed: bool,
    objectives: Vec<slo::Objective>,
}

#[derive(Serialize)]
struct Search<'a> {
    rates: &'a [u32],
    levels: &'a [u32],
    duration_seconds: u32,
    rounds: u32,
    targets: &'a slo::Latency,
    recommendation: Option<Pair>,
    at_rate_ceiling: bool,
    trials: Vec<Trial>,
}

impl Search<'_> {
    fn text(&self) -> String {
        let mut targets = vec!["100% success".to_string()];
        for (label, limit) in [
            ("first p95", self.targets.max_first_ms),
            ("end p95", self.targets.max_end_ms),
            ("end p99", self.targets.max_p99_ms),
        ] {
            if let Some(ms) = limit {
                targets.push(format!("{label} <= {ms} ms"));
            }
        }
        let mut lines = vec![
            targets.join(", "),
            "RPS  Cap  Round  Success    Done/s   First p95   End p95   End p99 (ms)".to_string(),
        ];
        for t in &self.trials {
            let num = |x: Option<f64>| x.map_or("n/a".into(), |v| format!("{v:.1}"));
            let failed = t
                .objectives
                .iter()
                .filter(|o| !o.passed)
                .map(|o| {
                    o.reason
                        .map_or(o.metric.to_string(), |why| format!("{} ({why})", o.metric))
                })
                .collect::<Vec<_>>();
            let verdict = if t.passed {
                "PASS".to_string()
            } else {
                format!("FAIL {}", failed.join(", "))
            };
            lines.push(format!(
                "{:>3} {:>4} {:>6} {:>8} {:>9.2} {:>11} {:>9} {:>9}   {verdict}",
                t.pair.rps,
                t.pair.concurrency,
                t.round,
                format!("{}/{}", t.succeeded, t.scheduled),
                t.completed_per_second,
                num(t.first_p95_ms.filter(|_| t.succeeded >= 20)),
                num(t.end_p95_ms.filter(|_| t.succeeded >= 20)),
                num(t.end_p99_ms.filter(|_| t.succeeded >= 100))
            ));
        }
        match self.recommendation {
            Some(pair) => lines.push(format!(
                "Highest passing rate was {} req/s with concurrency cap {} ({} passing rounds).",
                pair.rps, pair.concurrency, self.rounds
            )),
            None => {
                lines.push("No tested pair met every objective in every required round.".into())
            }
        }
        if self.at_rate_ceiling {
            lines.push(
                "Highest configured rate passed. Test higher rates to find the limit.".into(),
            );
        }
        lines.join("\n")
    }
}

async fn search(
    plan: &Plan,
    mut measure: impl AsyncFnMut(Pair, u32) -> Result<inferwhy::Report, &'static str>,
) -> Result<Search<'_>, &'static str> {
    let mut search = Search {
        rates: &plan.rates,
        levels: &plan.levels,
        duration_seconds: plan.duration,
        rounds: plan.rounds,
        targets: &plan.latency,
        recommendation: None,
        at_rate_ceiling: false,
        trials: Vec::new(),
    };
    'rates: for &rps in &plan.rates {
        'caps: for &concurrency in &plan.levels {
            let pair = Pair { rps, concurrency };
            for round in 1..=plan.rounds {
                let r = measure(pair, round).await?;
                let scheduled = r.workload.requests;
                let objectives = slo::objectives(&r, &plan.latency, 100., None);
                let passed = objectives.iter().all(|o| o.passed);
                search.trials.push(Trial {
                    pair,
                    round,
                    scheduled,
                    succeeded: r.succeeded,
                    failures: r.failures,
                    completed_per_second: r.requests_per_second,
                    first_p95_ms: r.first_output_ms.map(|d| d.p95),
                    end_p95_ms: r.end_to_end_ms.as_ref().map(|d| d.p95),
                    end_p99_ms: r.end_to_end_ms.and_then(|d| d.p99),
                    passed,
                    objectives,
                });
                if !passed {
                    continue 'caps;
                }
            }
            search.recommendation = Some(pair);
            search.at_rate_ceiling = rps == plan.rates[0];
            break 'rates;
        }
    }
    Ok(search)
}

fn filename(pair: Pair, round: u32) -> String {
    format!("rps-{}-c{}-round-{round}.json", pair.rps, pair.concurrency)
}

pub async fn run(
    target: &Target,
    options: &BenchOptions,
    mut plan: Plan,
    json: bool,
) -> Result<ExitCode, &'static str> {
    plan.prepare()?;
    if let Some(dir) = &plan.save_dir {
        create_sweep_dir(dir)?;
    }
    let search = search(&plan, async |pair, round| {
        let Pair { rps, concurrency } = pair;
        let schedule = Schedule {
            duration_seconds: plan.duration,
            requests_per_second: rps,
            timeout_seconds: options.timeout,
        };
        let scheduled = schedule.planned().ok_or("invalid capacity schedule")?;
        if !json && std::io::stderr().is_terminal() {
            eprintln!(
                "Testing {rps} req/s, cap {concurrency}, round {round}/{}",
                plan.rounds
            );
        }
        let r = engine::execute(
            target,
            options,
            scheduled,
            concurrency,
            Some(schedule),
            None,
        )
        .await?;
        if let Some(dir) = &plan.save_dir {
            save(&dir.join(filename(pair, round)), &r)?;
        }
        Ok(r)
    })
    .await?;
    if let Some(dir) = &plan.save_dir {
        let data = serde_json::to_vec_pretty(&search).map_err(|_| "cannot serialize search")?;
        write_new(&dir.join("capacity.json"), &data)?;
    }
    show(&search, json, || search.text())?;
    Ok(if search.recommendation.is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    })
}
