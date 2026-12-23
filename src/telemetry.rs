#[cfg(target_os = "linux")]
use nvml_wrapper::Nvml;
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Telemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<crate::counters::Window>,
    pub server_samples: u32,
    pub peak_waiting: Option<u64>,
    pub peak_running: Option<u64>,
    pub peak_kv_percent: Option<f64>,
    pub gpu_samples: u32,
    pub peak_gpu_busy_percent: Option<u32>,
    pub peak_vram_percent: Option<f64>,
    pub peak_power_w: Option<f64>,
}

fn peak<T: PartialOrd>(v: &mut Option<T>, n: T) {
    if v.as_ref().is_none_or(|prev| n > *prev) {
        *v = Some(n);
    }
}

impl Telemetry {
    /// Merge one polling interval into run-wide peaks. Counter deltas are
    /// measured separately at the boundaries of the run.
    pub fn merge_sample(&mut self, sample: &Self) {
        self.server_samples += sample.server_samples;
        self.gpu_samples += sample.gpu_samples;
        fn merge<T: PartialOrd>(dst: &mut Option<T>, src: Option<T>) {
            if let Some(value) = src {
                peak(dst, value);
            }
        }
        merge(&mut self.peak_waiting, sample.peak_waiting);
        merge(&mut self.peak_running, sample.peak_running);
        merge(&mut self.peak_kv_percent, sample.peak_kv_percent);
        merge(
            &mut self.peak_gpu_busy_percent,
            sample.peak_gpu_busy_percent,
        );
        merge(&mut self.peak_vram_percent, sample.peak_vram_percent);
        merge(&mut self.peak_power_w, sample.peak_power_w);
    }

    // Sum queue gauges across engines within a scrape. Cache pressure uses
    // the most occupied engine, since the ratios are not additive.
    pub fn scrape(&mut self, text: &str) {
        let mut waiting = None;
        let mut running = None;
        let mut cache = None;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((name, mut rest)) = line.split_once(['{', ' ', '\t']) else {
                continue;
            };
            if line.as_bytes()[name.len()] == b'{' {
                let Some((_, tail)) = rest.rsplit_once('}') else {
                    continue;
                };
                rest = tail;
            }
            let Some(n) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.)
            else {
                continue;
            };
            let add = |v: &mut Option<u64>| {
                if n.fract() == 0. && n < u64::MAX as f64 {
                    *v = Some(v.unwrap_or_default().saturating_add(n as u64));
                }
            };
            match name {
                "llamacpp:requests_deferred" | "vllm:num_requests_waiting" => add(&mut waiting),
                "llamacpp:requests_processing" | "vllm:num_requests_running" => add(&mut running),
                "vllm:kv_cache_usage_perc" | "vllm:gpu_cache_usage_perc" if n <= 1. => {
                    peak(&mut cache, n * 100.)
                }
                _ => {}
            }
        }
        if waiting.is_some() || running.is_some() || cache.is_some() {
            self.server_samples += 1;
        }
        if let Some(n) = waiting {
            peak(&mut self.peak_waiting, n);
        }
        if let Some(n) = running {
            peak(&mut self.peak_running, n);
        }
        if let Some(n) = cache {
            peak(&mut self.peak_kv_percent, n);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn gpu(&mut self, nvml: &Nvml, index: u32) {
        let Ok(gpu) = nvml.device_by_index(index) else {
            return;
        };
        let mut sampled = false;
        if let Ok(v) = gpu.memory_info()
            && v.total > 0
        {
            sampled = true;
            peak(
                &mut self.peak_vram_percent,
                v.used as f64 * 100. / v.total as f64,
            );
        }
        if let Ok(v) = gpu.utilization_rates() {
            sampled = true;
            peak(&mut self.peak_gpu_busy_percent, v.gpu);
        }
        if let Ok(v) = gpu.power_usage() {
            sampled = true;
            peak(&mut self.peak_power_w, f64::from(v) / 1000.);
        }
        if sampled {
            self.gpu_samples += 1;
        }
    }
}
