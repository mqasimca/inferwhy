use crate::{BenchOptions, Target};
use inferwhy::{
    Failure, Report, Schedule, Workload,
    counters::Snapshot,
    stream::{Sample, Stream},
    telemetry::Telemetry,
};
#[cfg(target_os = "linux")]
use nvml_wrapper::Nvml;
use reqwest::{Client, Response, redirect::Policy};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

pub fn client(timeout: u32) -> Result<Client, &'static str> {
    timed_client(Duration::from_secs(timeout.into()))
}

pub fn timed_client(timeout: Duration) -> Result<Client, &'static str> {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| "cannot create HTTP client")
}

async fn small_body(mut r: Response) -> Option<Vec<u8>> {
    if !r.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(b) = r.chunk().await.ok()? {
        if bytes.len() + b.len() > 2 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&b);
    }
    Some(bytes)
}

pub async fn models(c: &Client, port: u16) -> Result<Vec<String>, &'static str> {
    let msg = "cannot discover local models, check the port and /v1/models or specify --model";
    let r = c
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .send()
        .await
        .map_err(|_| msg)?;
    let bytes = small_body(r).await.ok_or(msg)?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| msg)?;
    let ids: Vec<_> = v["data"]
        .as_array()
        .ok_or(msg)?
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if ids.is_empty() {
        return Err(msg);
    }
    Ok(ids)
}

async fn metrics(c: &Client, port: u16) -> Option<String> {
    let response = c
        .get(format!("http://127.0.0.1:{port}/metrics"))
        .timeout(Duration::from_millis(400))
        .send()
        .await
        .ok()?;
    String::from_utf8(small_body(response).await?).ok()
}

pub async fn scrape(c: &Client, port: u16, stats: &mut Telemetry) {
    if let Some(text) = metrics(c, port).await {
        stats.scrape(&text);
    }
}

fn error(e: reqwest::Error) -> Failure {
    if e.is_timeout() {
        Failure::Timeout
    } else {
        Failure::Connection
    }
}

pub async fn request(client: &Client, port: u16, body: &Value) -> Result<Sample, Failure> {
    let start = Instant::now();
    let mut response = client
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .json(body)
        .send()
        .await
        .map_err(error)?;
    match response.status().as_u16() {
        200..=299 => {}
        429 => return Err(Failure::RateLimit),
        500..=599 => return Err(Failure::Server),
        _ => return Err(Failure::Client),
    }
    let mut stream = Stream::default();
    while let Some(chunk) = response.chunk().await.map_err(error)? {
        if stream.push(&chunk, start.elapsed())? {
            break;
        }
    }
    stream.finish(start.elapsed())
}

#[cfg(not(target_os = "linux"))]
pub fn gpu(_index: u32) -> Telemetry {
    Telemetry::default()
}

#[cfg(target_os = "linux")]
pub fn gpu(index: u32) -> Telemetry {
    let mut stats = Telemetry::default();
    if let Ok(n) = Nvml::init() {
        stats.gpu(&n, index);
    }
    stats
}

pub async fn run(
    target: &Target,
    b: &BenchOptions,
    requests: u32,
    concurrency: u32,
) -> Result<Report, &'static str> {
    execute(target, b, requests, concurrency, None, None).await
}

pub fn payload(model: &str, repeats: u32, max_tokens: u32, prefix: &str) -> Value {
    let prompt = format!(
        "{prefix}{}Count from 1 to 1000 in order, separated by spaces. Output only the numbers.",
        "The following is a repeatable local performance test. ".repeat(repeats as usize)
    );
    json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "temperature": 0,
        "stream": true,
        "stream_options": {"include_usage": true}
    })
}

pub async fn prepare(target: &Target, b: &BenchOptions) -> Result<(Client, String), &'static str> {
    let c = client(b.timeout)?;
    let model = if let Some(id) = &b.model {
        id.clone()
    } else {
        let mut ids = models(&c, target.port).await?;
        if ids.len() != 1 {
            return Err("multiple models available, select one with --model");
        }
        ids.pop().ok_or("no local models")?
    };
    let body = payload(&model, b.prompt_repeats, b.max_tokens, "");
    for _ in 0..b.warmup {
        if let Err(f) = request(&c, target.port, &body).await {
            return Err(match f {
                Failure::Timeout => "warmup timed out, try a longer --timeout",
                Failure::Connection => "warmup connection failed, check --port",
                Failure::Client => {
                    "warmup rejected, check model name, context length and stream_options support"
                }
                Failure::RateLimit => "warmup rate limited",
                Failure::Server => "server failed during warmup",
                _ => "invalid or incomplete streaming response during warmup",
            });
        }
    }

    Ok((c, model))
}

pub async fn monitored<T>(
    target: &Target,
    b: &BenchOptions,
    live: Option<&crate::dashboard::Live>,
    run: impl AsyncFnOnce(Instant) -> Result<T, &'static str>,
) -> Result<(T, f64, Telemetry), &'static str> {
    #[cfg(target_os = "linux")]
    let nvml = if b.no_gpu { None } else { Nvml::init().ok() };
    let metrics_client = client(1)?;
    let mut stats = Telemetry::default();
    let before = if b.no_metrics {
        None
    } else {
        metrics(&metrics_client, target.port)
            .await
            .map(|text| Snapshot::parse(&text))
    };
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let port = target.port;
    let start = Instant::now();
    if let Some(view) = &live {
        view.start(start);
    }
    let monitor = async {
        loop {
            tick.tick().await;
            let mut current = Telemetry::default();
            #[cfg(target_os = "linux")]
            if let Some(nvml) = &nvml {
                current.gpu(nvml, target.gpu);
            }
            if !b.no_metrics {
                scrape(&metrics_client, port, &mut current).await;
            }
            stats.merge_sample(&current);
            if let Some(view) = &live {
                view.sample(current);
            }
        }
    };
    let data = tokio::select! {biased; result=run(start)=>result?, _=monitor=>unreachable!()};
    let wall = start.elapsed().as_secs_f64() * 1000.;
    if let Some(before) = before
        && let Some(text) = metrics(&metrics_client, port).await
    {
        stats.window = before.until(&Snapshot::parse(&text));
    }
    Ok((data, wall, stats))
}

// Keep the absolute deadline even if the worker starts late. Windows reactor
// timers can overshoot the simulator's 10 ms window, so use the OS sleep
// primitive on a blocking worker without stalling the HTTP or metrics tasks.
pub async fn wait_for_arrival(due: Instant) -> Result<(), &'static str> {
    if due <= Instant::now() {
        return Ok(());
    }
    if cfg!(windows) {
        tokio::task::spawn_blocking(move || {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        })
        .await
        .map_err(|_| "arrival timer stopped")?;
    } else {
        tokio::time::sleep_until(due.into()).await;
    }
    Ok(())
}

pub async fn execute(
    target: &Target,
    b: &BenchOptions,
    requests: u32,
    concurrency: u32,
    schedule: Option<Schedule>,
    live: Option<crate::dashboard::Live>,
) -> Result<Report, &'static str> {
    if schedule.is_none() && concurrency > requests {
        return Err("concurrency must not exceed requests");
    }
    let (c, model) = prepare(target, b).await?;
    let body = payload(&model, b.prompt_repeats, b.max_tokens, "");
    let port = target.port;
    let (results, wall, stats) = monitored(target, b, live.as_ref(), async |start| {
        let mut tasks = JoinSet::new();
        let mut results = Vec::with_capacity(requests as usize);
        let spawn = |tasks: &mut JoinSet<_>| {
            let c = c.clone();
            let body = body.clone();
            let observer = live.clone();
            if let Some(view) = &observer {
                view.dispatched();
            }
            tasks.spawn(async move {
                let result = request(&c, port, &body).await;
                if let Some(view) = observer {
                    view.finished(&result);
                }
                result
            });
        };
        let stopped = |_| "request worker stopped";
        if let Some(plan) = schedule {
            // Deadlines are absolute. Never queue or replay expired arrivals.
            let deadline = |slot: u32| {
                start
                    + Duration::from_secs_f64(f64::from(slot) / f64::from(plan.requests_per_second))
            };
            for slot in 0..requests {
                wait_for_arrival(deadline(slot)).await?;
                while let Some(result) = tasks.try_join_next() {
                    results.push(result.map_err(stopped)?);
                }
                if Instant::now() >= deadline(slot + 1) {
                    if let Some(view) = &live {
                        view.skipped(Failure::SchedulerMiss);
                    }
                    results.push(Err(Failure::SchedulerMiss));
                } else if tasks.len() >= concurrency as usize {
                    if let Some(view) = &live {
                        view.skipped(Failure::AtCapacity);
                    }
                    results.push(Err(Failure::AtCapacity));
                } else {
                    spawn(&mut tasks);
                }
            }
            wait_for_arrival(deadline(requests)).await?;
        }
        // Drain paced work. Closed-loop benchmarks also refill completed slots.
        let mut remaining = if schedule.is_some() { 0 } else { requests };
        while remaining > 0 || !tasks.is_empty() {
            while remaining > 0 && tasks.len() < concurrency as usize {
                spawn(&mut tasks);
                remaining -= 1;
            }
            if let Some(result) = tasks.join_next().await {
                results.push(result.map_err(stopped)?);
            }
        }
        Ok(results)
    })
    .await?;
    let mut report = Report::new(
        Workload {
            requests,
            concurrency,
            max_tokens: b.max_tokens,
            warmup: b.warmup,
            prompt_repeats: b.prompt_repeats,
        },
        results,
        wall,
        stats,
    );
    if schedule.is_some() {
        // Older clients must not mistake paced results for fixed-count reports.
        report.schema = 2;
    }
    report.schedule = schedule;
    Ok(report)
}
