mod engine;
mod explain;
mod output;
mod tune;
use clap::{Args, Parser, Subcommand};
use inferwhy::Report;
use serde::Serialize;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    version,
    about = "Explain local LLM inference performance with streaming measurements"
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
    /// Emit structured JSON instead of text
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Args)]
struct Target {
    /// Local HTTP port on 127.0.0.1
    #[arg(long,default_value_t=8080,value_parser=clap::value_parser!(u16).range(1..))]
    port: u16,
    /// NVIDIA device index for whole-device measurements
    #[arg(long, default_value_t = 0)]
    gpu: u32,
}

#[derive(Subcommand)]
enum Action {
    /// Check local model discovery, server metrics and optional NVML support
    Doctor(Target),
    /// Run a fixed, synthetic streaming workload against a local server
    Benchmark {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        options: BenchOptions,
        /// Number of measured requests
        #[arg(long,default_value_t=10,value_parser=clap::value_parser!(u32).range(1..=10000))]
        requests: u32,
        /// Maximum simultaneous requests
        #[arg(short='c',long,default_value_t=1,value_parser=clap::value_parser!(u32).range(1..=128))]
        concurrency: u32,
        /// Write a new JSON file, refusing to replace an existing path
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// Recommend a client concurrency limit from repeated local benchmarks
    Tune {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        options: BenchOptions,
        #[command(flatten)]
        plan: tune::Plan,
    },
    /// Fail on a latency or throughput regression in matched saved reports
    Check {
        baseline: PathBuf,
        candidate: PathBuf,
        /// Allowed increase in either first-output or end-to-end p95 (%)
        #[arg(long,default_value_t=10,value_parser=clap::value_parser!(u32).range(0..=10000))]
        max_latency_increase: u32,
        /// Allowed decrease in output tokens per second (%)
        #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(0..=100))]
        max_throughput_drop: u32,
    },
    /// Read a single whole-device telemetry sample without contacting a server
    Gpu {
        #[arg(long, default_value_t = 0)]
        gpu: u32,
    },
    /// Diagnose one saved run, optionally against a lower-concurrency baseline
    Explain {
        file: PathBuf,
        /// Matched workload with fewer simultaneous requests
        #[arg(long)]
        baseline: Option<PathBuf>,
    },
    /// Inspect a saved JSON report offline
    Report { file: PathBuf },
    /// Compare a baseline and candidate without contacting a server
    Compare {
        baseline: PathBuf,
        candidate: PathBuf,
    },
}

#[derive(Args)]
struct BenchOptions {
    /// Use a specific model ID instead of discovering a single model
    #[arg(long)]
    model: Option<String>,
    /// Output length cap for each request
    #[arg(long,default_value_t=64,value_parser=clap::value_parser!(u32).range(1..=8192))]
    max_tokens: u32,
    /// Serial warmups excluded from results
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u32).range(0..=20))]
    warmup: u32,
    /// Repeat a fixed prefix to vary prompt length
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u32).range(0..=512))]
    prompt_repeats: u32,
    /// Timeout per request in seconds
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u32).range(1..=3600))]
    timeout: u32,
    /// Skip NVIDIA telemetry
    #[arg(long)]
    no_gpu: bool,
    /// Skip Prometheus scrapes
    #[arg(long)]
    no_metrics: bool,
}

fn load(path: &Path) -> Result<Report, &'static str> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(65537).read_to_end(&mut bytes))
        .map_err(|_| "cannot read report")?;
    if bytes.len() > 65536 {
        return Err("report exceeds 64 KiB");
    }
    let r: Report = serde_json::from_slice(&bytes).map_err(|_| "invalid report JSON")?;
    if r.schema != 1
        || !(1..=10000).contains(&r.workload.requests)
        || !(1..=r.workload.requests.min(128)).contains(&r.workload.concurrency)
        || !(1..=8192).contains(&r.workload.max_tokens)
        || r.workload.prompt_repeats > 512
        || r.workload.warmup > 20
        || [
            r.first_output_ms.as_ref(),
            r.end_to_end_ms.as_ref(),
            r.decode_ms_per_token.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|d| d.p50 < 0. || d.p95 < d.p50)
        || r.requests_per_second < 0.
        || r.tokens_per_second.is_some_and(|n| n < 0.)
        || r.succeeded > r.workload.requests
        || r.failures.values().map(|v| u64::from(*v)).sum::<u64>()
            != u64::from(r.workload.requests - r.succeeded)
        || r.telemetry.window.as_ref().is_some_and(|w| !w.valid())
        || r.telemetry.peak_gpu_busy_percent.is_some_and(|n| n > 100)
        || [r.telemetry.peak_vram_percent, r.telemetry.peak_kv_percent]
            .into_iter()
            .flatten()
            .any(|n| !(0.0..=100.0).contains(&n))
        || r.wall_ms <= 0.
        || (r.succeeded > 0 && (r.first_output_ms.is_none() || r.end_to_end_ms.is_none()))
    {
        return Err("invalid or unsupported report");
    }
    Ok(r)
}

#[derive(Serialize)]
struct Document<'a> {
    #[serde(flatten)]
    data: &'a Report,
    advice: Vec<&'static str>,
}

fn document(data: &Report) -> Document<'_> {
    Document {
        data,
        advice: data.advice(),
    }
}

fn save(path: &Path, r: &Report) -> Result<(), &'static str> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "cannot create report, use a new writable path")?;
    let data = serde_json::to_vec_pretty(&document(r)).map_err(|_| "cannot serialize report")?;
    f.write_all(&data)
        .and_then(|_| f.write_all(b"\n"))
        .map_err(|_| "cannot write report")
}

fn show<T: Serialize>(
    data: &T,
    json: bool,
    text: impl FnOnce() -> String,
) -> Result<(), &'static str> {
    let msg = if json {
        serde_json::to_string_pretty(data).map_err(|_| "cannot serialize output")?
    } else {
        text()
    };
    match writeln!(io::stdout().lock(), "{msg}") {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err("cannot write output"),
        _ => Ok(()),
    }
}

fn exit_status(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn run(cli: Cli) -> Result<ExitCode, &'static str> {
    let json = cli.json;
    let report = match cli.action {
        Action::Gpu { gpu } => {
            let t = engine::gpu(gpu);
            if t.gpu_samples == 0 {
                return Err("NVIDIA telemetry unavailable, check driver and device index");
            }
            show(&t, json, || output::gpu(&t))?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Doctor(t) => {
            let client = engine::client(5)?;
            let models = engine::models(&client, t.port)
                .await
                .map(|v| v.len())
                .unwrap_or(0);
            let mut telemetry = engine::gpu(t.gpu);
            engine::scrape(&client, t.port, &mut telemetry).await;
            let status = serde_json::json!({"models":models,"telemetry":telemetry});
            show(&status, json, || output::doctor(models, &telemetry))?;
            return Ok(exit_status(models > 0));
        }
        Action::Tune {
            target,
            options,
            plan,
        } => {
            let result = tune::run(&target, &options, plan).await?;
            show(&result, json, || result.text())?;
            return Ok(exit_status(result.recommended_concurrency.is_some()));
        }
        Action::Check {
            baseline,
            candidate,
            max_latency_increase,
            max_throughput_drop,
        } => {
            let result = output::check(
                &load(&baseline)?,
                &load(&candidate)?,
                max_latency_increase,
                max_throughput_drop,
            )?;
            show(&result, json, || result.text())?;
            return Ok(if result.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(3)
            });
        }
        Action::Benchmark {
            target,
            options,
            requests,
            concurrency,
            save: dest,
        } => {
            if dest.as_ref().is_some_and(|p| p.exists()) {
                return Err("report already exists, choose a new --save path");
            }
            let r = engine::run(&target, &options, requests, concurrency).await?;
            if let Some(path) = dest {
                save(&path, &r)?;
            }
            r
        }
        Action::Explain { file, baseline } => {
            let r = load(&file)?;
            let base = baseline.as_deref().map(load).transpose()?;
            let diagnosis = explain::diagnose(&r, base.as_ref())?;
            show(&diagnosis, json, || diagnosis.text())?;
            return Ok(exit_status(r.failures.is_empty()));
        }
        Action::Report { file } => load(&file)?,
        Action::Compare {
            baseline,
            candidate,
        } => {
            let a = load(&baseline)?;
            let b = load(&candidate)?;
            let d = output::compare(&a, &b)?;
            show(&d, json, || d.text())?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    show(&report, json, || output::report(&report))?;
    Ok(exit_status(report.failures.is_empty()))
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("inferwhy: {e}");
            ExitCode::FAILURE
        }
    }
}
