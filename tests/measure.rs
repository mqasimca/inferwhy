use inferwhy::{
    Failure, Report, Workload, distribution,
    stream::{Sample, Stream},
    telemetry::Telemetry,
};
use std::time::Duration;
const FIRST: &str = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"嗨\"}}]}\r\n\r\n";
const FINAL: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"abc\"}}]}\n\ndata: {\"choices\":[],\n data: ignored\ndata: \"usage\":{\"completion_tokens\":4}}\n\ndata: [DONE]\n\n";

#[test]
fn handles_every_byte_boundary() -> Result<(), Failure> {
    let mut s = Stream::default();
    s.push(b": comment\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",Duration::from_millis(2))?;
    for b in FIRST.as_bytes() {
        s.push(&[*b], Duration::from_millis(10))?;
    }
    assert!(s.push(FINAL.as_bytes(), Duration::from_millis(40))?);
    let result = s.finish(Duration::from_millis(55))?;
    assert_eq!(result.first_ms, 10.);
    assert_eq!(result.completion_tokens, Some(4));
    assert_eq!(result.decode_ms_per_token, Some(10.));
    assert_eq!(result.elapsed_ms, 55.);
    Ok(())
}

#[test]
fn handles_reasoning_and_buffered_chunks() -> Result<(), Failure> {
    let mut s = Stream::default();
    s.push(
        format!("{FIRST}{FINAL}").as_bytes(),
        Duration::from_millis(8),
    )?;
    assert!(
        s.finish(Duration::from_millis(8))?
            .decode_ms_per_token
            .is_none()
    );
    Ok(())
}

#[test]
fn incomplete_stream_is_a_failure() -> Result<(), Failure> {
    let mut s = Stream::default();
    s.push(FIRST.as_bytes(), Duration::ZERO)?;
    assert!(matches!(s.finish(Duration::ZERO), Err(Failure::Incomplete)));
    Ok(())
}

#[test]
fn done_without_output_is_not_a_success() -> Result<(), Failure> {
    let mut s = Stream::default();
    s.push(b"data: [DONE]\n\n", Duration::ZERO)?;
    assert!(matches!(s.finish(Duration::ZERO), Err(Failure::Empty)));
    Ok(())
}

#[test]
fn protocol_errors_are_bounded() {
    for (input, kind) in [
        (b"data: broken\n\n".to_vec(), Failure::Protocol),
        (b"data: {\"error\":{}}\n\n".to_vec(), Failure::Server),
        (vec![1; 1024 * 1024 + 1], Failure::Protocol),
    ] {
        assert_eq!(Stream::default().push(&input, Duration::ZERO), Err(kind));
    }
}

#[test]
fn percentiles_use_nearest_rank() {
    let d = distribution((1..=20).rev().map(f64::from).collect());
    assert!(d.is_some_and(|d| d.p50 == 10. && d.p95 == 19.));
    assert!(distribution(Vec::new()).is_none());
}

#[test]
fn metrics_aggregate_across_engines_and_keep_peaks() {
    let mut t = Telemetry::default();
    t.scrape(include_str!("fixtures/metrics.prom"));
    t.scrape("vllm:num_requests_waiting 1\nvllm:kv_cache_usage_perc 0.7");
    t.scrape("vllm:kv_cache_usage_perc NaN\nvllm:num_requests_waiting -2");
    assert_eq!(t.peak_waiting, Some(5));
    assert_eq!(t.peak_running, Some(4));
    assert_eq!(t.peak_kv_percent, Some(92.5));
    assert_eq!(t.server_samples, 2);
}
#[test]
fn llama_metrics_do_not_invent_kv_occupancy() {
    let mut t = Telemetry::default();
    t.scrape("llamacpp:requests_deferred 0\nllamacpp:requests_processing 2");
    assert_eq!(t.peak_waiting, Some(0));
    assert_eq!(t.peak_running, Some(2));
    assert_eq!(t.peak_kv_percent, None);
}
fn report(n: Option<u32>) -> Report {
    let sample = |tokens| {
        Ok(Sample {
            first_ms: 10.,
            elapsed_ms: 100.,
            completion_tokens: tokens,
            decode_ms_per_token: None,
        })
    };
    let mut t = Telemetry::default();
    t.scrape(include_str!("fixtures/metrics.prom"));
    Report::new(
        Workload {
            requests: 3,
            concurrency: 2,
            warmup: 1,
            prompt_repeats: 1,
            max_tokens: 50,
        },
        vec![sample(Some(20)), Err(Failure::RateLimit), sample(n)],
        500.,
        t,
    )
}
#[test]
fn rate_uses_wall_clock_and_completed_requests() {
    let r = report(Some(30));
    assert_eq!(r.tokens_per_second, Some(100.));
    assert_eq!(r.succeeded, 2);
    assert_eq!(r.requests_per_second, 4.);
    assert_eq!(r.failures.get(&Failure::RateLimit), Some(&1));
    assert!(r.advice().iter().any(|s| s.contains("queued")));
    assert!(r.advice().iter().any(|s| s.contains("KV cache")));
}
#[test]
fn partial_usage_does_not_count_chunks() {
    let r = report(None);
    assert!(r.tokens_per_second.is_none());
    assert!(r.output_tokens.is_none());
}

#[test]
fn merging_live_samples_preserves_run_peaks_and_counts() {
    let mut total = Telemetry::default();
    for (busy, queued) in [(98, 0), (51, 4), (21, 0)] {
        let mut sample = Telemetry {
            gpu_samples: 1,
            peak_gpu_busy_percent: Some(busy),
            ..Telemetry::default()
        };
        sample.scrape(&format!("llamacpp:requests_deferred {queued}"));
        total.merge_sample(&sample);
    }
    total.merge_sample(&Telemetry::default());
    assert_eq!((total.server_samples, total.gpu_samples), (3, 3));
    assert_eq!(total.peak_gpu_busy_percent, Some(98));
    assert_eq!(total.peak_waiting, Some(4));
}
