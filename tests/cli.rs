use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_inferwhy"))
}
fn private(out: &Output) {
    for bytes in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("PRIVATE_MARKER"));
    }
}
#[test]
fn rejects_invalid_limits() -> Result {
    for pair in [
        ["--requests", "0"],
        ["--timeout", "0"],
        ["--port", "0"],
        ["--concurrency", "129"],
        ["--max-tokens", "0"],
    ] {
        assert_eq!(
            cli().arg("benchmark").args(pair).output()?.status.code(),
            Some(2)
        );
    }
    assert_eq!(
        cli()
            .args(["benchmark", "--concurrency", "2", "--requests", "1"])
            .output()?
            .status
            .code(),
        Some(1)
    );
    Ok(())
}
#[test]
fn avoids_echoing_file_paths() -> Result {
    let out = cli().args(["report", "PRIVATE_MARKER/missing"]).output()?;
    private(&out);
    assert_eq!(out.status.code(), Some(1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_loopback_contract() -> Result {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let model = "PRIVATE_MARKER";
    let complete = move |Json(body): Json<Value>| {
        let calls = counter.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            if body["model"] == "limit" {
                return (StatusCode::TOO_MANY_REQUESTS, "PRIVATE_MARKER");
            }
            if body["model"] == "timeout" {
                tokio::time::sleep(Duration::from_secs(3)).await;
                return (StatusCode::GATEWAY_TIMEOUT, "PRIVATE_MARKER");
            }
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["model"], model);
            tokio::time::sleep(Duration::from_millis(60)).await;
            (
                StatusCode::OK,
                concat!(include_str!("fixtures/completion.sse"), "\n"),
            )
        }
    };
    let server = Router::new()
        .route(
            "/v1/models",
            get(move || async move { Json(json!({"data":[{"id":model}]})) }),
        )
        .route(
            "/metrics",
            get(|| async { include_str!("fixtures/metrics.prom") }),
        )
        .route("/v1/chat/completions", post(complete));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port().to_string();
    let handle = tokio::spawn(async move { axum::serve(socket, server).await });
    let dir = std::env::temp_dir().join(format!("inferwhy-{}-{port}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join("PRIVATE_MARKER.json");
    let run = || {
        let mut c = cli();
        c.args([
            "benchmark",
            "--port",
            &port,
            "--requests",
            "4",
            "--concurrency",
            "2",
            "--no-gpu",
            "--json",
            "--save",
        ])
        .arg(&path);
        c.output()
    };
    let out = run()?;
    private(&out);
    assert!(out.status.success());
    let data = fs::read_to_string(&path)?;
    assert!(!data.contains(model));
    let v: Value = serde_json::from_str(&data)?;
    assert_eq!(v["output_tokens"], 20);
    assert_eq!(v["succeeded"], 4);
    assert_eq!(v["telemetry"]["peak_waiting"], 5);
    assert_eq!(count.load(Ordering::SeqCst), 5);
    assert!(!run()?.status.success());
    assert_eq!(fs::read_to_string(&path)?, data);
    assert!(cli().arg("report").arg(&path).output()?.status.success());
    let compare = cli()
        .args(["compare", "--json"])
        .arg(&path)
        .arg(&path)
        .output()?;
    assert_eq!(
        serde_json::from_slice::<Value>(&compare.stdout)?["tokens_per_second_change_percent"],
        0.
    );
    for (id, kind) in [("limit", "rate_limit"), ("timeout", "timeout")] {
        let out = cli()
            .args([
                "benchmark",
                "--port",
                &port,
                "--requests",
                "1",
                "--warmup",
                "0",
                "--model",
                id,
                "--no-gpu",
                "--no-metrics",
                "--timeout",
                "1",
                "--json",
            ])
            .output()?;
        private(&out);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout)?["failures"][kind],
            1
        );
    }
    fs::write(&path, "{}")?;
    assert!(!cli().arg("report").arg(&path).output()?.status.success());
    fs::remove_dir_all(dir)?;
    handle.abort();
    Ok(())
}

#[test]
fn regression_exit_codes_and_thresholds() -> Result {
    use inferwhy::{Report, Workload, stream::Sample, telemetry::Telemetry};
    let dir = std::env::temp_dir().join(format!("inferwhy-gate-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let base = dir.join("base.json");
    let candidate = dir.join("candidate.json");
    let mut report = Report::new(
        Workload {
            requests: 20,
            concurrency: 2,
            max_tokens: 10,
            warmup: 1,
            prompt_repeats: 1,
        },
        (0..20)
            .map(|_| {
                Ok(Sample {
                    first_ms: 100.,
                    elapsed_ms: 200.,
                    completion_tokens: Some(10),
                    decode_ms_per_token: None,
                })
            })
            .collect(),
        4000.,
        Telemetry::default(),
    );
    fs::write(&base, serde_json::to_vec(&report)?)?;
    let check =
        |r: &Report, extra: &[&str]| -> std::result::Result<Output, Box<dyn std::error::Error>> {
            fs::write(&candidate, serde_json::to_vec(r)?)?;
            Ok(cli()
                .args(["check", "--json"])
                .arg(&base)
                .arg(&candidate)
                .args(extra)
                .output()?)
        };
    report.first_output_ms = inferwhy::distribution(vec![110.; 20]);
    report.end_to_end_ms = inferwhy::distribution(vec![220.; 20]);
    report.tokens_per_second = Some(47.5);
    report.wall_ms = 200000. / 47.5;
    assert!(check(&report, &[])?.status.success());
    let out = check(
        &report,
        &["--max-latency-increase", "9", "--max-throughput-drop", "4"],
    )?;
    assert_eq!(out.status.code(), Some(3));
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["passed"], false);
    assert_eq!(
        result["regressions"],
        json!(["first-output p95", "end-to-end p95", "tokens/s"])
    );
    report.workload.concurrency = 3;
    assert_eq!(check(&report, &[])?.status.code(), Some(1));
    report.workload.concurrency = 2;
    report.output_tokens = None;
    assert_eq!(check(&report, &[])?.status.code(), Some(1));
    report.output_tokens = Some(200);
    report.tokens_per_second = None;
    assert_eq!(check(&report, &[])?.status.code(), Some(1));
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tune_saves_private_reusable_reports_and_enforces_cap() -> Result {
    let server = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            concat!(include_str!("fixtures/completion.sse"), "\n")
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port().to_string();
    let handle = tokio::spawn(async move { axum::serve(socket, server).await });
    let dir = std::env::temp_dir().join(format!("inferwhy-tune-{}-{port}", std::process::id()));
    let tune = || {
        let mut cmd = cli();
        cmd.args([
            "tune",
            "--levels",
            "2,1",
            "--port",
            &port,
            "--model",
            "PRIVATE_MARKER",
            "--no-gpu",
            "--no-metrics",
            "--rounds",
            "2",
            "--requests",
            "2",
            "--warmup",
            "0",
            "--json",
        ]);
        cmd
    };
    let out = tune().arg("--save-dir").arg(&dir).output()?;
    private(&out);
    assert!(out.status.success());
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert!(matches!(
        data["recommended_concurrency"].as_u64(),
        Some(1 | 2)
    ));
    assert_eq!(fs::read_dir(&dir)?.count(), 4);
    let saved = dir.join("round-2-c2.json");
    assert!(cli().arg("report").arg(&saved).output()?.status.success());
    assert!(!fs::read_to_string(&saved)?.contains("PRIVATE_MARKER"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(dir.metadata()?.permissions().mode() & 0o077, 0);
        assert_eq!(saved.metadata()?.permissions().mode() & 0o077, 0);
    }
    assert!(
        !tune()
            .arg("--save-dir")
            .arg(&dir)
            .output()?
            .status
            .success()
    );
    let out = tune().args(["--max-first-ms", "1"]).output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(serde_json::from_slice::<Value>(&out.stdout)?["recommended_concurrency"].is_null());
    fs::remove_dir_all(dir)?;
    handle.abort();
    Ok(())
}

#[test]
fn invalid_sweeps_fail_before_contacting_the_server() -> Result {
    for levels in ["1", "2,2", "1,21"] {
        let out = cli().args(["tune", "--levels", levels]).output()?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("distinct levels"));
    }
    for args in [
        ["--levels", "0,1"],
        ["--rounds", "0"],
        ["--max-first-ms", "0"],
    ] {
        assert_eq!(
            cli().arg("tune").args(args).output()?.status.code(),
            Some(2)
        );
    }
    Ok(())
}

#[test]
fn diagnoses_offline_and_requires_evidence_for_recommendations() -> Result {
    let dir = std::env::temp_dir().join(format!("inferwhy-explain-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join("PRIVATE_MARKER.json");
    let base = dir.join("baseline.json");
    let mut r = json!({
        "schema":1, "workload":{"requests":20,"concurrency":2,"warmup":1,"prompt_repeats":1,"max_tokens":16},
        "succeeded":20, "failures":{}, "wall_ms":3200, "output_tokens":320,"tokens_per_second":100,
        "requests_per_second":6.25, "first_output_ms":{"p50":50,"p95":100},
        "end_to_end_ms":{"p50":150,"p95":200},
        "telemetry":{"server_samples":8,"gpu_samples":0,"peak_waiting":0},
        "advice":["PRIVATE_MARKER"]
    });
    fs::write(&base, serde_json::to_vec(&r)?)?;
    let explain =
        |report: &Value, paired: bool| -> std::result::Result<Output, Box<dyn std::error::Error>> {
            fs::write(&path, serde_json::to_vec(report)?)?;
            let mut cmd = cli();
            cmd.args(["explain", "--json"]).arg(&path);
            if paired {
                cmd.arg("--baseline").arg(&base);
            }
            let out = cmd.output()?;
            private(&out);
            Ok(out)
        };
    let old = explain(&r, false)?;
    assert!(old.status.success());
    let v: Value = serde_json::from_slice(&old.stdout)?;
    assert!(v["recommended_concurrency"].is_null());
    assert!(v["limitations"].as_array().is_some_and(|a| !a.is_empty()));
    assert!(!explain(&r, true)?.status.success());

    r["workload"]["concurrency"] = json!(4);
    r["first_output_ms"]["p95"] = json!(150);
    let no_queue = explain(&r, true)?;
    assert!(no_queue.status.success());
    assert!(
        serde_json::from_slice::<Value>(&no_queue.stdout)?["recommended_concurrency"].is_null()
    );
    r["telemetry"] = json!({"server_samples":8,"peak_waiting":2,"peak_kv_percent":95,
        "gpu_samples":8,"peak_vram_percent":97,"peak_gpu_busy_percent":100,
        "window":{"mean_queue_ms":5,"mean_prefill_ms":8,"mean_decode_ms":70,"preemptions":2,
        "mean_tokens_per_step":3,"prefix_hit_percent":60}});
    let out = explain(&r, true)?;
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(v["recommended_concurrency"], 2);
    assert_eq!(v["throughput_scaling_percent"], 50.);
    let findings = v["findings"].as_array().ok_or("missing findings")?;
    for code in [
        "diminishing_returns",
        "server_queue",
        "kv_cache_pressure",
        "preemptions",
        "high_vram",
        "gpu_activity",
        "prefix_reuse",
        "batching",
        "phase_timing",
    ] {
        assert!(findings.iter().any(|f| f["code"] == code), "{code}");
    }
    for f in findings {
        for key in ["confidence", "evidence", "limitation", "experiment"] {
            assert!(f[key].as_str().is_some_and(|s| !s.is_empty()));
        }
    }
    r["telemetry"]["window"]["prefix_hit_percent"] = json!(101);
    assert!(!explain(&r, false)?.status.success());
    r["telemetry"]["window"] = Value::Null;
    r["output_tokens"] = json!(319);
    assert!(!explain(&r, true)?.status.success());
    r["succeeded"] = json!(19);
    r["failures"] = json!({"timeout":1});
    let failed = explain(&r, false)?;
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stdout).contains("request_failures"));
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_counter_window_excludes_warmups_and_strips_labels() -> Result {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let server = Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { concat!(include_str!("fixtures/completion.sse"), "\n") }
            }),
        )
        .route(
            "/metrics",
            get(move || {
                let n = count.load(Ordering::SeqCst);
                async move {
                    format!("vllm:num_preemptions_total{{model_name=\"PRIVATE_MARKER\"}} {n}\n")
                }
            }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = socket.local_addr()?.port().to_string();
    let handle = tokio::spawn(async move { axum::serve(socket, server).await });
    let out = cli()
        .args([
            "benchmark",
            "--json",
            "--port",
            &port,
            "--model",
            "bench",
            "--requests",
            "3",
            "--warmup",
            "2",
            "--no-gpu",
        ])
        .output()?;
    private(&out);
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?["telemetry"]["window"]["preemptions"],
        3
    );
    handle.abort();
    Ok(())
}

#[test]
fn dashboard_requires_a_terminal_before_sending_load() -> Result {
    for flag in [None, Some("--json")] {
        let out = cli()
            .args(["dashboard", "--port", "1"])
            .args(flag)
            .output()?;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("interactive"));
        assert!(out.stdout.is_empty());
    }
    Ok(())
}
