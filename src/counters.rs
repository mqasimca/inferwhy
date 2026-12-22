//! Difference vLLM counters outside the timed workload. Labels stay in memory.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub mean_prefill_ms: Option<f64>,
    pub mean_decode_ms: Option<f64>,
    pub mean_queue_ms: Option<f64>,
    pub preemptions: Option<u64>,
    pub prefix_hit_percent: Option<f64>,
    pub mean_tokens_per_step: Option<f64>,
}

const METRICS: [&str; 11] = [
    "request_prefill_time_seconds_sum",
    "request_prefill_time_seconds_count",
    "request_decode_time_seconds_sum",
    "request_decode_time_seconds_count",
    "request_queue_time_seconds_sum",
    "request_queue_time_seconds_count",
    "iteration_tokens_total_sum",
    "iteration_tokens_total_count",
    "num_preemptions_total",
    "prefix_cache_hits_total",
    "prefix_cache_queries_total",
];

type Series = BTreeMap<String, f64>;

#[derive(Default)]
pub struct Snapshot(BTreeMap<&'static str, Series>);

impl Snapshot {
    pub fn parse(text: &str) -> Self {
        let mut result = Self::default();
        for line in text.lines().filter_map(|l| l.trim().strip_prefix("vllm:")) {
            let Some(pos) = line.find(['{', ' ', '\t']) else {
                continue;
            };
            let Some(&name) = METRICS.iter().find(|&&n| n == &line[..pos]) else {
                continue;
            };
            let tail = &line[pos..];
            let (labels, rest) = if tail.starts_with('{') {
                let Some(end) = tail.rfind('}') else { continue };
                tail.split_at(end + 1)
            } else {
                ("", tail)
            };
            let value = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(f64::NAN);
            let series = result.0.entry(name).or_default();
            // Ambiguous duplicate series must never contribute a plausible delta.
            series
                .entry(labels.to_owned())
                .and_modify(|v| *v = f64::NAN)
                .or_insert(value);
        }
        result
    }

    pub fn until(&self, end: &Self) -> Option<Window> {
        let delta = |name: &str| -> Option<f64> {
            let a = self.0.get(name)?;
            let b = end.0.get(name)?;
            if a.len() != b.len() {
                return None;
            }
            a.iter().try_fold(0., |sum, (labels, &old)| {
                let new = *b.get(labels)?;
                let total: f64 = sum + (new - old);
                (old >= 0. && new >= old && total.is_finite()).then_some(total)
            })
        };
        let ratio = |numerator: &str, denominator: &str, scale: f64| -> Option<f64> {
            if !self
                .0
                .get(numerator)?
                .keys()
                .eq(self.0.get(denominator)?.keys())
            {
                return None;
            }
            let n = delta(numerator)?;
            let d = delta(denominator)?;
            let value = n / d * scale;
            (d > 0. && d.fract() == 0. && value.is_finite()).then_some(value)
        };
        let ms = |phase: &str| {
            ratio(
                &format!("request_{phase}_time_seconds_sum"),
                &format!("request_{phase}_time_seconds_count"),
                1000.,
            )
        };
        let w = Window {
            mean_prefill_ms: ms("prefill"),
            mean_decode_ms: ms("decode"),
            mean_queue_ms: ms("queue"),
            preemptions: delta("num_preemptions_total")
                .filter(|v| v.fract() == 0. && *v < u64::MAX as f64)
                .map(|v| v as u64),
            prefix_hit_percent: ratio(
                "prefix_cache_hits_total",
                "prefix_cache_queries_total",
                100.,
            )
            .filter(|v| *v <= 100.),
            mean_tokens_per_step: ratio(
                "iteration_tokens_total_sum",
                "iteration_tokens_total_count",
                1.,
            ),
        };
        (w != Window::default()).then_some(w)
    }
}

impl Window {
    pub fn valid(&self) -> bool {
        [
            self.mean_prefill_ms,
            self.mean_decode_ms,
            self.mean_queue_ms,
            self.mean_tokens_per_step,
        ]
        .into_iter()
        .flatten()
        .all(|n| n >= 0.)
            && self
                .prefix_hit_percent
                .is_none_or(|n| (0.0..=100.0).contains(&n))
    }
}
