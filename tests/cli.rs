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
