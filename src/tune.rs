use crate::{BenchOptions, Target, engine, save};
use clap::Args;
use inferwhy::Report;
use serde::Serialize;
use std::{fs::DirBuilder, path::PathBuf};

#[derive(Args)]
pub struct Plan {
    /// Distinct concurrency levels to test
    #[arg(long, value_delimiter=',', default_value="1,2,4,8", value_parser=clap::value_parser!(u32).range(1..=128))]
    levels: Vec<u32>,
    /// Measured requests per level per round
    #[arg(long,default_value_t=20,value_parser=clap::value_parser!(u32).range(1..=10000))]
    requests: u32,
    /// Rotate the starting level after each round
    #[arg(long,default_value_t=3,value_parser=clap::value_parser!(u32).range(1..=9))]
    rounds: u32,
    /// Require first-output p95 at or below this many milliseconds in every round
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    max_first_ms: Option<u32>,
    /// Create a new private directory for individual benchmark reports
    #[arg(long)]
    save_dir: Option<PathBuf>,
}

#[derive(Serialize)]
struct Level {
    concurrency: u32,
    median_tokens_per_second: Option<f64>,
    worst_first_p95_ms: Option<f64>,
    peak_waiting: Option<u64>,
    excluded: Option<&'static str>,
}

fn summarize(c: u32, reports: &[Report], cap: Option<u32>) -> Level {
    let worst = reports
        .iter()
        .filter_map(|r| r.first_output_ms.as_ref().map(|d| d.p95))
        .reduce(f64::max);
    let mut rates: Vec<_> = reports.iter().filter_map(|r| r.tokens_per_second).collect();
    rates.sort_by(f64::total_cmp);
    let failed = reports.iter().any(|r| !r.failures.is_empty());
    let median = if failed || rates.is_empty() || rates.len() != reports.len() {
        None
    } else {
        Some((rates[rates.len() / 2] + rates[(rates.len() - 1) / 2]) / 2.)
    };
    let excluded = if failed {
        Some("request failures")
    } else if median.is_none() || worst.is_none() {
        Some("missing measurements")
    } else if cap
        .zip(worst)
        .is_some_and(|(limit, ms)| ms > f64::from(limit))
    {
        Some("latency limit exceeded")
    } else {
        None
    };
    Level {
        concurrency: c,
        median_tokens_per_second: median,
        worst_first_p95_ms: worst,
        peak_waiting: reports
            .iter()
            .filter_map(|r| r.telemetry.peak_waiting)
            .max(),
        excluded,
    }
}

fn choose(levels: &[Level]) -> Option<u32> {
    let eligible = levels.iter().filter(|l| l.excluded.is_none());
    let best = eligible
        .clone()
        .filter_map(|l| l.median_tokens_per_second)
        .reduce(f64::max)?;
    eligible
        .filter(|l| l.median_tokens_per_second.is_some_and(|v| v >= best * 0.95))
        .map(|l| l.concurrency)
        .min()
}

#[derive(Serialize)]
pub struct Sweep {
    rounds: u32,
    requests_per_level_per_round: u32,
    max_first_ms: Option<u32>,
    levels: Vec<Level>,
    pub recommended_concurrency: Option<u32>,
}

impl Sweep {
    pub fn text(&self) -> String {
        let mut lines = vec![
            format!(
                "{} rounds, {} requests per level per round",
                self.rounds, self.requests_per_level_per_round
            ),
            "Concurrency   Median tok/s   Worst first p95 (ms)   Peak waiting".to_owned(),
        ];
        for l in &self.levels {
            let num = |v: Option<f64>| v.map_or("n/a".into(), |v| format!("{v:.2}"));
            lines.push(format!(
                "{:>11}   {:>12}   {:>20}   {:>12}   {}",
                l.concurrency,
                num(l.median_tokens_per_second),
                num(l.worst_first_p95_ms),
                l.peak_waiting.map_or("n/a".into(), |n| n.to_string()),
                l.excluded.unwrap_or("")
            ));
        }
        lines.push(self.recommended_concurrency.map_or_else(
            || "No eligible concurrency level.".to_owned(),
            |n| {
                format!(
                    "Recommended concurrency {n} (lowest within 5% of best eligible throughput)."
                )
            },
        ));
        if self.requests_per_level_per_round < 20 {
            lines.push("Fewer than 20 requests per run. Treat p95 as a rough indicator.".into());
        }
        lines.join("\n")
    }
}

pub async fn run(
    target: &Target,
    options: &BenchOptions,
    mut plan: Plan,
) -> Result<Sweep, &'static str> {
    plan.levels.sort_unstable();
    if !(2..=16).contains(&plan.levels.len())
        || plan.levels.windows(2).any(|w| w[0] == w[1])
        || plan.levels.iter().any(|n| *n > plan.requests)
    {
        return Err("choose 2 to 16 distinct levels, each at most --requests");
    }
    if let Some(path) = &plan.save_dir {
        let mut dir = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(path)
            .map_err(|_| "cannot create sweep directory, choose a new writable path")?;
    }
    let mut groups: Vec<Vec<Report>> = plan.levels.iter().map(|_| Vec::new()).collect();
    for round in 0..plan.rounds {
        for step in 0..plan.levels.len() {
            let i = (round as usize + step) % plan.levels.len();
            let c = plan.levels[i];
            let report = engine::run(target, options, plan.requests, c).await?;
            if let Some(dir) = &plan.save_dir {
                save(&dir.join(format!("round-{}-c{c}.json", round + 1)), &report)?;
            }
            groups[i].push(report);
        }
    }
    let levels: Vec<_> = plan
        .levels
        .iter()
        .zip(groups)
        .map(|(&c, reports)| summarize(c, &reports, plan.max_first_ms))
        .collect();
    Ok(Sweep {
        rounds: plan.rounds,
        requests_per_level_per_round: plan.requests,
        max_first_ms: plan.max_first_ms,
        recommended_concurrency: choose(&levels),
        levels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use inferwhy::{Failure, Workload, stream::Sample, telemetry::Telemetry};

    fn run(first_ms: f64, tokens: Option<u32>) -> Report {
        Report::new(
            Workload {
                requests: 1,
                concurrency: 1,
                max_tokens: 128,
                warmup: 0,
                prompt_repeats: 1,
            },
            vec![Ok(Sample {
                first_ms,
                elapsed_ms: 500.,
                completion_tokens: tokens,
                decode_ms_per_token: None,
            })],
            1000.,
            Telemetry::default(),
        )
    }

    #[test]
    fn median_rejects_outliers_and_cap_applies_to_every_round() {
        let measurements = [run(50., Some(99)), run(51., Some(5)), run(50., Some(100))];
        let level = summarize(1, &measurements, Some(50));
        assert_eq!(level.median_tokens_per_second, Some(99.));
        assert_eq!(level.worst_first_p95_ms, Some(51.));
        assert_eq!(choose(&[level]), None);
        assert_eq!(choose(&[summarize(1, &measurements, Some(51))]), Some(1));
        assert_eq!(
            summarize(1, &measurements[..2], None).median_tokens_per_second,
            Some(52.)
        );
    }

    #[test]
    fn chooses_lowest_near_best_eligible_rate() {
        let level = |c, n, ms| summarize(c, &[run(ms, Some(n))], Some(100));
        assert_eq!(
            choose(&[
                level(8, 120, 101.),
                level(4, 100, 90.),
                level(1, 94, 20.),
                level(2, 95, 45.)
            ]),
            Some(2)
        );
    }

    #[test]
    fn excludes_incomplete_levels() {
        let mut failed = run(10., Some(100));
        failed.failures.insert(Failure::Timeout, 1);
        assert_eq!(
            choose(&[
                summarize(1, &[failed], None),
                summarize(2, &[run(20., Some(80)), run(10., None)], None)
            ]),
            None
        );
    }
}
