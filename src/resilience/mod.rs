//! Probe the production request path with controlled, serial loopback failures.
mod server;
use crate::{engine, show, write_new};
use clap::ValueEnum;
use inferwhy::Failure;
use serde::Serialize;
use server::Server;
use std::{
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Fault {
    Timeout,
    RateLimit,
    Interrupted,
    ServerError,
}

impl Fault {
    fn spec(self) -> (&'static str, Failure) {
        match self {
            Self::Timeout => ("timeout", Failure::Timeout),
            Self::RateLimit => ("rate-limit", Failure::RateLimit),
            Self::Interrupted => ("interrupted", Failure::Incomplete),
            Self::ServerError => ("server-error", Failure::Server),
        }
    }
}

#[derive(clap::Args, Serialize)]
pub struct Args {
    /// Faults to exercise in order, separated by commas
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "timeout,rate-limit,interrupted,server-error"
    )]
    fault: Vec<Fault>,
    /// Consecutive injected failures per scenario
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u32).range(1..=10))]
    failures: u32,
    /// Number of consecutive healthy responses required after injection
    #[arg(long,default_value_t=3,value_parser=clap::value_parser!(u32).range(1..=20))]
    recovery_probes: u32,
    /// Request timeout in milliseconds
    #[arg(long,default_value_t=250,value_parser=clap::value_parser!(u32).range(50..=5000))]
    timeout_ms: u32,
    /// Wait before each recovery probe, including the first
    #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u32).range(0..=2000))]
    interval_ms: u32,
    /// Delay only the first response after the fault sequence
    #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u32).range(0..=5000))]
    restore_delay_ms: u32,
    /// Fail if confirmation exceeds this many milliseconds after the final fault
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    max_recovery_ms: Option<u32>,
    /// Save the complete JSON result to a new file
    #[arg(long)]
    #[serde(skip)]
    save: Option<PathBuf>,
}

#[derive(Serialize)]
struct Probe {
    received: bool,
    failure: Option<Failure>,
    elapsed_ms: f64,
}

impl Probe {
    fn healthy(&self) -> bool {
        self.received && self.failure.is_none()
    }
}

async fn probe(client: &reqwest::Client, server: &Server, mode: &str) -> Probe {
    let body = engine::payload(mode, 1, 1, "");
    let before = server.handled();
    let start = Instant::now();
    let failure = engine::request(client, server.port, &body).await.err();
    Probe {
        received: server.handled() == before + 1,
        failure,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.,
    }
}

#[derive(Serialize)]
struct Scenario {
    fault: Fault,
    baseline: Probe,
    expected_failure: Failure,
    injected: Vec<Probe>,
    detected: u32,
    recovery: Vec<Probe>,
    first_success_ms: Option<f64>,
    confirmed_ms: Option<f64>,
    passed: bool,
    reason: Option<&'static str>,
}

async fn exercise(
    client: &reqwest::Client,
    server: &Server,
    args: &Args,
    fault: Fault,
) -> Scenario {
    let baseline = probe(client, server, "healthy").await;
    let (mode, expected_failure) = fault.spec();
    let mut injected = Vec::new();
    for _ in 0..args.failures {
        injected.push(probe(client, server, mode).await);
    }
    let start = Instant::now();
    let mut recovery = Vec::new();
    let mut first_success_ms = None;
    let mut elapsed = 0.;
    for i in 0..args.recovery_probes {
        if args.interval_ms > 0 {
            tokio::time::sleep(Duration::from_millis(args.interval_ms.into())).await;
        }
        let response = probe(client, server, if i == 0 { "restored" } else { "healthy" }).await;
        elapsed = start.elapsed().as_secs_f64() * 1000.;
        if response.healthy() && first_success_ms.is_none() {
            first_success_ms = Some(elapsed);
        }
        recovery.push(response);
    }
    let confirmed_ms = recovery.iter().all(Probe::healthy).then_some(elapsed);
    let detected = injected
        .iter()
        .filter(|p| p.received && p.failure == Some(expected_failure))
        .count() as u32;
    let reason = if !baseline.healthy() {
        Some("baseline_failed")
    } else if detected != args.failures {
        Some("fault_mismatch")
    } else if confirmed_ms.is_none() {
        Some("recovery_failed")
    } else if args
        .max_recovery_ms
        .is_some_and(|limit| elapsed > f64::from(limit))
    {
        Some("recovery_too_slow")
    } else {
        None
    };
    Scenario {
        fault,
        baseline,
        expected_failure,
        injected,
        detected,
        recovery,
        first_success_ms,
        confirmed_ms,
        passed: reason.is_none(),
        reason,
    }
}

#[derive(Serialize)]
struct Report<'a> {
    schema: &'static str,
    version: &'static str,
    settings: &'a Args,
    scenarios: Vec<Scenario>,
    passed: bool,
}

impl Report<'_> {
    fn text(&self) -> String {
        let mut lines = vec![
            "Local client resilience · synthetic loopback server".to_owned(),
            "Fault          Detected   First OK (ms)   Confirmed (ms)   Verdict".to_owned(),
        ];
        let ms = |v: Option<f64>| v.map_or("n/a".into(), |n| format!("{n:.1}"));
        for s in &self.scenarios {
            let verdict = s
                .reason
                .map_or("PASS".to_owned(), |why| format!("FAIL {why}"));
            lines.push(format!(
                "{:<14} {:>8} {:>15} {:>16}   {verdict}",
                s.fault.spec().0,
                format!("{}/{}", s.detected, s.injected.len()),
                ms(s.first_success_ms),
                ms(s.confirmed_ms)
            ));
        }
        lines.push(format!("Confirmation requires {} healthy probes. The clock includes a {} ms wait before each probe.",self.settings.recovery_probes,self.settings.interval_ms));
        lines.join("\n")
    }
}

pub async fn run(args: Args, json: bool) -> Result<ExitCode, &'static str> {
    if args.fault.len() > 4 {
        return Err("choose at most four fault scenarios");
    }
    if args.save.as_ref().is_some_and(|p| p.exists()) {
        return Err("choose a new report path");
    }
    let timeout = Duration::from_millis(args.timeout_ms.into());
    let client = engine::timed_client(timeout)?;
    let server =
        Server::start(timeout, Duration::from_millis(args.restore_delay_ms.into())).await?;
    let mut scenarios = Vec::new();
    for &fault in &args.fault {
        scenarios.push(exercise(&client, &server, &args, fault).await);
    }
    drop(server);
    let passed = scenarios.iter().all(|s| s.passed);
    let report = Report {
        schema: "inferwhy.resilience.v1",
        version: env!("CARGO_PKG_VERSION"),
        settings: &args,
        scenarios,
        passed,
    };
    if let Some(path) = &args.save {
        write_new(
            path,
            &serde_json::to_vec_pretty(&report)
                .map_err(|_| "cannot serialize resilience report")?,
        )?;
    }
    show(&report, json, || report.text())?;
    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(4)
    })
}
