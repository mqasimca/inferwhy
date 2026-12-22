//! Aggregate measurements from a fixed synthetic streaming chat workload.
pub mod counters;
pub mod stream;
pub mod telemetry;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use stream::Sample;
use telemetry::Telemetry;

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Timeout,
    Connection,
    RateLimit,
    Client,
    Server,
    Protocol,
    Incomplete,
    Empty,
    AtCapacity,
    SchedulerMiss,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workload {
    pub requests: u32,
    pub concurrency: u32,
    pub max_tokens: u32,
    pub warmup: u32,
    pub prompt_repeats: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Distribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p90: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99: Option<f64>,
    /// Non-cumulative buckets. Last bucket includes everything above 5000 ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub histogram: Option<[u32; 11]>,
    pub p50: f64,
    pub p95: f64,
}

pub const BOUNDS_MS: [u32; 10] = [5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000];

pub fn distribution(mut v: Vec<f64>) -> Option<Distribution> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let percentile = |p: usize| v[(v.len() * p).div_ceil(100) - 1];
    let mut counts = [0; 11];
    for &value in &v {
        counts[BOUNDS_MS.partition_point(|&upper| f64::from(upper) < value)] += 1;
    }
    Some(Distribution {
        p90: Some(percentile(90)),
        p99: Some(percentile(99)),
        histogram: Some(counts),
        p50: percentile(50),
        p95: percentile(95),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub duration_seconds: u32,
    pub requests_per_second: u32,
    pub timeout_seconds: u32,
}

impl Schedule {
    pub fn planned(self) -> Option<u32> {
        if !(1..=3600).contains(&self.duration_seconds)
            || !(1..=200).contains(&self.requests_per_second)
            || !(1..=3600).contains(&self.timeout_seconds)
        {
            return None;
        }
        let count = self.duration_seconds * self.requests_per_second;
        (count <= 100_000).then_some(count)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    pub schema: u32,
    pub workload: Workload,
    pub succeeded: u32,
    pub failures: BTreeMap<Failure, u32>,
    pub wall_ms: f64,
    pub first_output_ms: Option<Distribution>,
    pub end_to_end_ms: Option<Distribution>,
    pub decode_ms_per_token: Option<Distribution>,
    pub output_tokens: Option<u64>,
    pub tokens_per_second: Option<f64>,
    pub requests_per_second: f64,
    pub telemetry: Telemetry,
}

impl Report {
    pub fn new(
        workload: Workload,
        results: Vec<Result<Sample, Failure>>,
        wall_ms: f64,
        telemetry: Telemetry,
    ) -> Self {
        let mut failures = BTreeMap::new();
        let mut ok = Vec::new();
        for item in results {
            match item {
                Ok(v) => ok.push(v),
                Err(kind) => *failures.entry(kind).or_default() += 1,
            }
        }
        let succeeded = ok.len() as u32;
        let output_tokens = if ok.is_empty() {
            None
        } else {
            ok.iter()
                .map(|s| s.completion_tokens.map(u64::from))
                .sum::<Option<u64>>()
        };
        Self {
            schema: 1,
            schedule: None,
            workload,
            succeeded,
            failures,
            wall_ms,
            first_output_ms: distribution(ok.iter().map(|s| s.first_ms).collect()),
            end_to_end_ms: distribution(ok.iter().map(|s| s.elapsed_ms).collect()),
            decode_ms_per_token: distribution(
                ok.iter().filter_map(|s| s.decode_ms_per_token).collect(),
            ),
            output_tokens,
            tokens_per_second: output_tokens.map(|n| n as f64 * 1000. / wall_ms),
            requests_per_second: f64::from(succeeded) * 1000. / wall_ms,
            telemetry,
        }
    }

    pub fn advice(&self) -> Vec<&'static str> {
        let mut hints = Vec::new();
        if self.failures.contains_key(&Failure::AtCapacity) {
            hints.push("The client skipped arrivals at its in-flight cap. Check the cap and server queue before increasing load.");
        }
        if self.failures.contains_key(&Failure::SchedulerMiss) {
            hints.push("The client missed arrival deadlines. Reduce the offered rate or isolate the load generator.");
        }
        if !self.failures.is_empty() {
            hints.push("Some requests failed. Resolve errors before comparing latency.");
        }
        if self.succeeded == 0 {
            return hints;
        }
        if self.output_tokens.is_none() {
            hints.push("Missing completion usage. Token throughput is unavailable because stream events can contain multiple tokens.");
        }
        if self.telemetry.peak_waiting.is_some_and(|n| n > 0) {
            hints.push("The server reported queued requests. Repeat with lower concurrency and compare first-output latency.");
        }
        if self.telemetry.peak_kv_percent.is_some_and(|v| v >= 90.) {
            hints.push("KV cache occupancy reached 90%. Test shorter prompts and check for preemptions before attributing delays to cache pressure.");
        }
        if self.telemetry.peak_vram_percent.is_some_and(|v| v >= 95.) {
            hints.push("Device memory reached 95%. Check other workloads and server memory reservations before raising concurrency.");
        }
        if self.succeeded < 20 {
            hints.push("Fewer than 20 successes. Treat p95 as a rough indicator.");
        }
        hints
    }
}
