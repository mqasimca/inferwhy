use inferwhy::counters::Snapshot;

#[test]
fn weighted_server_means_and_prefix_tokens() -> Result<(), &'static str> {
    let start = Snapshot::parse(
        r#"vllm:request_prefill_time_seconds_sum{engine="0"} 1
vllm:request_prefill_time_seconds_sum{engine="1"} 3
vllm:request_prefill_time_seconds_count{engine="0"} 2
vllm:request_prefill_time_seconds_count{engine="1"} 6
vllm:prefix_cache_queries_total 500
vllm:prefix_cache_hits_total 50
vllm:iteration_tokens_total_count 5
vllm:iteration_tokens_total_sum 12
vllm:num_preemptions_total 8"#,
    );
    let end = Snapshot::parse(
        r#"vllm:request_prefill_time_seconds_sum{engine="1"} 3.5
vllm:request_prefill_time_seconds_sum{engine="0"} 1.5
vllm:request_prefill_time_seconds_count{engine="0"} 3
vllm:request_prefill_time_seconds_count{engine="1"} 9
vllm:prefix_cache_queries_total 600
vllm:prefix_cache_hits_total 130
vllm:iteration_tokens_total_sum 32
vllm:iteration_tokens_total_count 10
vllm:num_preemptions_total 11"#,
    );
    let w = start.until(&end).ok_or("no window")?;
    assert_eq!(w.mean_prefill_ms, Some(250.));
    assert_eq!(w.mean_queue_ms, None);
    assert_eq!(w.mean_decode_ms, None);
    assert_eq!(w.mean_tokens_per_step, Some(4.));
    assert_eq!(w.preemptions, Some(3));
    assert_eq!(w.prefix_hit_percent, Some(80.));
    Ok(())
}

#[test]
fn reset_or_replaced_series_cannot_be_hidden_by_other_engines() {
    let a = Snapshot::parse(
        "vllm:num_preemptions_total{e=\"0\"} 4\nvllm:num_preemptions_total{e=\"1\"} 8",
    );
    for b in [
        "vllm:num_preemptions_total{e=\"0\"} 3\nvllm:num_preemptions_total{e=\"1\"} 30",
        "vllm:num_preemptions_total{e=\"1\"} 20",
        "vllm:num_preemptions_total{e=\"2\"} 9\nvllm:num_preemptions_total{e=\"1\"} 8",
    ] {
        assert!(a.until(&Snapshot::parse(b)).is_none());
    }
}

#[test]
fn invalid_and_ambiguous_counters_stay_unavailable() {
    let a = Snapshot::parse("vllm:num_preemptions_total 0");
    for suffix in ["NaN", "9.5", "inf", "-1", "2\nvllm:num_preemptions_total 3"] {
        assert!(
            a.until(&Snapshot::parse(&format!(
                "vllm:num_preemptions_total {suffix}"
            )))
            .is_none()
        );
    }
    let b = Snapshot::parse("vllm:prefix_cache_hits_total 1\nvllm:prefix_cache_queries_total 1");
    assert!(b.until(&b).is_none());
    assert!(
        b.until(&Snapshot::parse(
            "vllm:prefix_cache_hits_total 3\nvllm:prefix_cache_queries_total 2"
        ))
        .is_none()
    );
}
