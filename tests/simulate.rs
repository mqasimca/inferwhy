use axum::{Json, Router, routing::post};
use serde_json::Value;
use std::{
    fs,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn cli() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_inferwhy"));
    cmd.args([
        "simulate",
        "--json",
        "--model",
        "PRIVATE_MARKER",
        "--no-gpu",
        "--no-metrics",
    ]);
    cmd
}

fn plan(args: &[&str]) -> std::result::Result<Value, Box<dyn std::error::Error>> {
    let o = cli().arg("--plan-only").args(args).output()?;
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!String::from_utf8_lossy(&o.stdout).contains("PRIVATE_MARKER"));
    Ok(serde_json::from_slice(&o.stdout)?)
}

#[test]
fn poisson_offsets_are_seeded_and_independent_of_shape() -> Result {
    let a = plan(&["--seed", "42"])?;
    assert_eq!(a, plan(&["--seed", "42"])?);
    let events = a["events"].as_array().ok_or("events")?;
    assert_eq!(events[0]["offset_us"], 59798);
    assert_eq!(events[1]["offset_us"], 426426);
    assert_ne!(
        events[0]["offset_us"],
        plan(&["--seed", "43"])?["events"][0]["offset_us"]
    );
    let b = plan(&["--profile", "long-prompt"])?;
    assert_eq!(events.len(), b["events"].as_array().ok_or("events")?.len());
    for (i, e) in events.iter().enumerate() {
        let other = &b["events"][i];
        assert_eq!(e["offset_us"], other["offset_us"]);
        assert_eq!(other["prompt_repeats"], 32);
        assert_eq!(other["max_tokens"], 16);
        assert!(e["offset_us"].as_u64().is_some_and(|n| n < 30_000_000));
    }
    Ok(())
}

#[test]
fn burst_counts_include_remainder_and_limits_apply_before_network() -> Result {
    let v = plan(&["--arrival", "burst", "--duration", "5", "--rps", "2"])?;
    let events = v["events"].as_array().ok_or("events")?;
    assert_eq!(events.len(), 14);
    assert_eq!(events[1]["phase"], "baseline");
    assert_eq!(events[2]["phase"], "burst");
    assert_eq!(events[8]["phase"], "recovery");
    assert_eq!(events[8]["offset_us"], 2_000_000);
    for args in [
        ["--arrival", "burst", "--duration", "2"],
        ["--duration", "3600", "--rps", "200"],
    ] {
        assert_eq!(
            cli().arg("--plan-only").args(args).output()?.status.code(),
            Some(1)
        );
    }
    assert_eq!(
        cli()
            .args([
                "--plan-only",
                "--arrival",
                "burst",
                "--duration",
                "3600",
                "--rps",
                "20"
            ])
            .output()?
            .status
            .code(),
        Some(1)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simulation_saves_the_offered_mix_and_groups_out_of_order_responses() -> Result {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let records = seen.clone();
    let server = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(data): Json<Value>| {
            let seen = records.clone();
            async move {
                let text = data["messages"][0]["content"].as_str().unwrap_or_default();
                let n = text.matches("repeatable local").count();
                let cap = data["max_tokens"].as_u64().unwrap_or_default();
                if let Ok(mut rows) = seen.lock() {
                    rows.push((n, cap));
                }
                if cap == 64 {
                    tokio::time::sleep(Duration::from_millis(260)).await;
                }
                concat!(include_str!("fixtures/completion.sse"), "\n")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, server).await });
    let dir = std::env::temp_dir().join(format!("inferwhy-sim-{}-{port}", std::process::id()));
    let args = [
        "--arrival",
        "fixed",
        "--duration",
        "2",
        "--rps",
        "5",
        "--warmup",
        "0",
        "--port",
        &port,
    ];
    let run = || cli().args(args).arg("--save-dir").arg(&dir).output();
    let out = run()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        result,
        serde_json::from_slice::<Value>(&fs::read(dir.join("simulation.json"))?)?
    );
    let schedule = plan(&args)?;
    assert_eq!(
        schedule,
        serde_json::from_slice::<Value>(&fs::read(dir.join("schedule.json"))?)?
    );
    assert_eq!(result["overall"]["succeeded"], 10);
    assert_eq!(result["overall"]["output_tokens"], 50);
    assert_eq!(result["by_phase"]["steady"], result["overall"]);
    assert!(
        result["by_class"]["long-output"]["end_to_end_ms"]["p50"]
            .as_f64()
            .is_some_and(|ms| ms >= 260.)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE_MARKER"));
    assert_eq!(run()?.status.code(), Some(1));
    let received = seen.lock().map_err(|_| "poisoned")?;
    assert_eq!(received.len(), 10);
    assert!(
        received.contains(&(32, 16)) && received.contains(&(1, 16)) && received.contains(&(1, 64))
    );
    fs::remove_dir_all(dir)?;
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn burst_counts_skips_and_tracks_work_that_crosses_into_recovery() -> Result {
    let server = Router::new().route(
        "/v1/chat/completions",
        post(|Json(data): Json<Value>| async move {
            let text = data["messages"][0]["content"].as_str().unwrap_or_default();
            if text.starts_with("Trial 1.") {
                tokio::time::sleep(Duration::from_millis(1230)).await;
            }
            concat!(include_str!("fixtures/completion.sse"), "\n")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, server).await });
    let out = cli()
        .args([
            "--arrival",
            "burst",
            "--profile",
            "short",
            "--duration",
            "3",
            "--rps",
            "1",
            "-c",
            "1",
            "--warmup",
            "0",
            "--port",
            &port,
        ])
        .output()?;
    server.abort();
    assert_eq!(out.status.code(), Some(1));
    let r: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(r["overall"]["scheduled"], 5);
    assert_eq!(r["overall"]["succeeded"], 2);
    assert_eq!(r["by_class"]["short"], r["overall"]);
    assert_eq!(r["by_phase"]["burst"]["failures"]["at_capacity"], 2);
    assert_eq!(r["by_phase"]["recovery"]["failures"]["at_capacity"], 1);
    assert_eq!(r["by_phase"]["recovery"]["output_tokens"], Value::Null);
    assert!(r["burst_drain_ms"].as_f64().is_some_and(|n| n >= 230.));
    Ok(())
}
